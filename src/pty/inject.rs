//! TCP injection server — accepts text on a local port and writes to PTY master.

use anyhow::{Context, Result};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// First byte of a query. A query is this, `SCREEN`, a space, the token and LF.
const QUERY_PREFIX: u8 = 0x00;
/// First byte of text to type: this, the token, then the text up to EOF.
const TEXT_PREFIX: u8 = 0x01;
const TOKEN_LEN: usize = 32;
const TEXT_HEADER_LEN: usize = 1 + TOKEN_LEN;
// Bound incomplete requests as well as the PTY queue. Larger requests are
// rejected rather than letting a sender hold unbounded memory in the proxy.
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_CLIENTS: usize = 32;
/// At most one warning of a kind per this long: whoever connects sets the pace.
const WARN_INTERVAL: Duration = Duration::from_secs(5);

/// Where to reach a proxy's inject server, and the secret it asks for. A
/// loopback port is open to every account on the machine; the token, kept in
/// the private database, is not. `None` for a proxy started by an hcom from
/// before tokens, which would type one into the terminal.
#[derive(Clone, Default)]
pub struct InjectAddr {
    pub port: u16,
    pub token: Option<String>,
}

impl InjectAddr {
    /// Bytes to send, followed by EOF, to have `text` typed.
    pub fn text_request(&self, text: &[u8]) -> Vec<u8> {
        let mut request = Vec::with_capacity(TEXT_HEADER_LEN + text.len());
        if let Some(token) = &self.token {
            request.push(TEXT_PREFIX);
            request.extend_from_slice(token.as_bytes());
        }
        request.extend_from_slice(text);
        request
    }

    /// Bytes to send, followed by EOF, to get the screen as JSON.
    pub fn screen_request(&self) -> Vec<u8> {
        match &self.token {
            Some(token) => format!("\0SCREEN {token}\n").into_bytes(),
            None => b"\0SCREEN\n".to_vec(),
        }
    }
}

#[derive(Default)]
struct WarnLimit(Option<Instant>);

impl WarnLimit {
    fn warn(&mut self, event: &str, message: &str) {
        if self.0.is_none_or(|last| last.elapsed() >= WARN_INTERVAL) {
            self.0 = Some(Instant::now());
            crate::log::log_warn("native", event, message);
        }
    }
}

/// Result of reading from an inject client
pub enum InjectResult {
    /// Text to inject into PTY
    Inject(String),
    /// Query command — client removed from vec, caller must respond via stream
    Query(QueryClient),
    /// No data ready yet
    Pending,
    /// Client removed without a usable request
    Dropped,
}

/// A query client removed from the connection pool, ready for response
pub struct QueryClient {
    stream: TcpStream,
    pub command: QueryCommand,
}

#[derive(Debug)]
pub enum QueryCommand {
    Screen,
    Unknown,
}

impl QueryClient {
    /// Send response and close connection
    pub fn respond(mut self, response: &str) {
        let _ = self.stream.write_all(response.as_bytes());
        let _ = self.stream.flush();
        // stream dropped here, connection closed
    }
}

/// TCP server for text injection
pub struct InjectServer {
    listener: TcpListener,
    port: u16,
    token: String,
    clients: Vec<(TcpStream, Vec<u8>)>,
    accept_warnings: WarnLimit,
    client_warnings: WarnLimit,
}

impl InjectServer {
    /// Create a new injection server on localhost
    pub fn new() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").context("Failed to bind inject server")?;
        let port = listener.local_addr()?.port();

        // Set non-blocking
        listener.set_nonblocking(true)?;

        Ok(Self {
            listener,
            port,
            token: uuid::Uuid::new_v4().simple().to_string(),
            clients: Vec::new(),
            accept_warnings: WarnLimit::default(),
            client_warnings: WarnLimit::default(),
        })
    }

    /// Get the port the server is listening on
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Port and token, for whoever may talk to this server.
    pub fn addr(&self) -> InjectAddr {
        InjectAddr {
            port: self.port,
            token: Some(self.token.clone()),
        }
    }

    /// Get the listener raw file descriptor for polling (Unix poll loop only).
    #[cfg(unix)]
    pub fn listener_raw_fd(&self) -> i32 {
        self.listener.as_raw_fd()
    }

    /// Screen queries remain readable even when the child stops consuming input.
    #[cfg(unix)]
    pub fn pollable_clients(&self, input_budget: usize) -> Vec<(usize, i32)> {
        self.clients
            .iter()
            .enumerate()
            .filter_map(|(index, (stream, buffer))| {
                let mut first = [0u8; 1];
                let peek = stream.peek(&mut first).ok();
                let query = buffer
                    .first()
                    .copied()
                    .or_else(|| (peek == Some(1)).then_some(first[0]))
                    == Some(QUERY_PREFIX);
                let text = buffer.get(TEXT_HEADER_LEN..).unwrap_or_default();
                let can_read = if peek == Some(0) && !buffer.is_empty() {
                    let decoded_len = Self::process_inject_data(text).len();
                    decoded_len <= input_budget || decoded_len > MAX_REQUEST_BYTES
                } else {
                    text.len() < input_budget || text.len() >= MAX_REQUEST_BYTES
                };
                // An unclassified idle connection must stay polled so a SCREEN
                // command arriving later wakes the proxy under input backpressure.
                let unknown = buffer.is_empty() && peek.is_none();
                (query || can_read || unknown).then_some((index, stream.as_raw_fd()))
            })
            .collect()
    }

    /// Number of connected inject clients (portable; the Unix loop uses
    /// `pollable_clients`, but tests and the Windows loop need this
    /// without raw fds).
    #[cfg(any(test, windows))]
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// Accept a new connection.
    ///
    /// Returns `true` if one was taken off the queue, `false` if there was none
    /// or it could not be accepted (out of file descriptors, or the peer is
    /// already gone). The caller uses this to apply backoff: on macOS a
    /// non-blocking listener can keep reporting POLLIN via poll() even after the
    /// accept queue is drained, and a failure can repeat at once. A connection
    /// problem is never a reason to end the session.
    pub fn accept(&mut self) -> bool {
        let accepted = self.listener.accept().and_then(|(stream, _addr)| {
            stream.set_nonblocking(true)?;
            Ok(stream)
        });
        match accepted {
            Ok(stream) if self.clients.len() >= MAX_CLIENTS => {
                let _ = (&stream).write_all(b"error: too many pending injection clients\n");
                true
            }
            Ok(stream) => {
                self.clients.push((stream, Vec::new()));
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(e) => {
                self.accept_warnings.warn(
                    "inject.accept_failed",
                    &format!("Failed to accept an injection client: {e}"),
                );
                false
            }
        }
    }

    /// Read from a client by index.
    #[cfg(any(windows, test))]
    pub fn read_client(&mut self, index: usize) -> InjectResult {
        self.read_client_with_budget(index, MAX_REQUEST_BYTES)
    }

    /// Remove a client that can't be served, telling it why.
    fn drop_client(&mut self, index: usize, reply: &str) -> InjectResult {
        let (mut stream, _) = self.clients.remove(index);
        let _ = stream.write_all(reply.as_bytes());
        InjectResult::Dropped
    }

    fn is_token(&self, given: &[u8]) -> bool {
        // Look at every byte, so the time taken says nothing about the token.
        given.len() == self.token.len()
            && given
                .iter()
                .zip(self.token.as_bytes())
                .fold(0, |diff, (a, b)| diff | (a ^ b))
                == 0
    }

    /// The query in a complete request, or `None` for text. `Err` if the
    /// request doesn't carry the token.
    fn authorize(&self, request: &[u8]) -> Result<Option<QueryCommand>, ()> {
        match request.split_first() {
            Some((&QUERY_PREFIX, query)) => {
                let query = query.trim_ascii();
                let space = query.iter().position(|b| *b == b' ').ok_or(())?;
                if !self.is_token(&query[space + 1..]) {
                    return Err(());
                }
                Ok(Some(match &query[..space] {
                    b"SCREEN" => QueryCommand::Screen,
                    _ => QueryCommand::Unknown,
                }))
            }
            Some((&TEXT_PREFIX, rest)) if self.is_token(rest.get(..TOKEN_LEN).ok_or(())?) => {
                Ok(None)
            }
            _ => Err(()),
        }
    }

    pub fn read_client_with_budget(&mut self, index: usize, input_budget: usize) -> InjectResult {
        if index >= self.clients.len() {
            return InjectResult::Pending;
        }

        let (stream, buffer) = &mut self.clients[index];
        let mut buf = [0u8; 8192];

        let mut read_bytes = 0;
        loop {
            let mut first = [0u8; 1];
            let query = buffer
                .first()
                .copied()
                .or_else(|| (stream.peek(&mut first).ok() == Some(1)).then_some(first[0]))
                == Some(QUERY_PREFIX);
            // The budget is for the text; the header never reaches the PTY.
            let limit = if query {
                MAX_REQUEST_BYTES
            } else {
                input_budget.min(MAX_REQUEST_BYTES)
            } + TEXT_HEADER_LEN;
            let capacity = limit.saturating_sub(buffer.len());
            let count = buf.len().min(capacity);
            // At the budget boundary, only consume EOF. Leave further bytes
            // in TCP so the sender experiences backpressure until PTY input drains.
            if count == 0 {
                let mut peek = [0u8; 1];
                match stream.peek(&mut peek) {
                    Ok(0) => {}
                    Ok(_) if buffer.len() >= MAX_REQUEST_BYTES + TEXT_HEADER_LEN => {
                        self.client_warnings.warn(
                            "inject.request_too_large",
                            "Rejected injection request exceeding 1 MiB",
                        );
                        return self.drop_client(index, "error: injection request exceeds 1 MiB\n");
                    }
                    _ => return InjectResult::Pending,
                }
            }
            // A one-byte read here observes the EOF established by peek above.
            match stream.read(&mut buf[..count.max(1)]) {
                Ok(0) => break, // EOF - client closed, process the data
                Ok(n) => {
                    buffer.extend_from_slice(&buf[..n]);
                    read_bytes += n;
                    if read_bytes >= 64 * 1024 {
                        return InjectResult::Pending;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    return InjectResult::Pending;
                }
                Err(e) => {
                    self.client_warnings.warn(
                        "inject.read_failed",
                        &format!("Lost an injection client: {e}"),
                    );
                    self.clients.remove(index);
                    return InjectResult::Dropped;
                }
            }
        }

        let request = &self.clients[index].1;
        match self.authorize(request) {
            Err(()) => {
                self.client_warnings.warn(
                    "inject.unauthorized",
                    "Refused an injection request without this session's token",
                );
                self.drop_client(index, "error: unauthorized\n")
            }
            Ok(Some(command)) => {
                let (stream, _) = self.clients.remove(index);
                InjectResult::Query(QueryClient { stream, command })
            }
            Ok(None) => {
                let text = Self::process_inject_data(&request[TEXT_HEADER_LEN..]);
                if text.len() > MAX_REQUEST_BYTES {
                    return self.drop_client(index, "error: decoded injection exceeds 1 MiB\n");
                }
                if text.len() > input_budget {
                    return InjectResult::Pending;
                }
                self.clients.remove(index);
                InjectResult::Inject(text)
            }
        }
    }

    /// Process injection data: decode and strip trailing LF
    /// Fix #7: Use UTF-8 with Latin-1 fallback instead of lossy (which mangles bytes)
    fn process_inject_data(data: &[u8]) -> String {
        let mut text = match String::from_utf8(data.to_vec()) {
            Ok(s) => s,
            Err(_) => {
                // Fallback to Latin-1 (preserves all byte values as chars)
                data.iter().map(|&b| b as char).collect()
            }
        };

        // Strip single trailing LF (from echo/nc), preserve CR for submit
        if text.ends_with('\n') {
            text.pop();
        }

        text
    }
}

#[cfg(test)]
mod tests {
    use super::{InjectAddr, InjectResult, InjectServer, QueryCommand, TEXT_HEADER_LEN};
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpStream};
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn accept_returns_false_when_queue_is_empty() {
        let mut server = InjectServer::new().unwrap();

        assert!(!server.accept());
        assert_eq!(server.client_count(), 0);
    }

    #[test]
    fn accept_returns_true_when_connection_is_pending() {
        let mut server = InjectServer::new().unwrap();
        let _client = TcpStream::connect(("127.0.0.1", server.port())).unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        let accepted = loop {
            if server.accept() {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(10));
        };

        assert!(accepted);
        assert_eq!(server.client_count(), 1);
    }

    /// Poll `f` until it returns true or a second passes; under load the
    /// loopback connect and its bytes are not visible to the server instantly.
    fn eventually(mut f: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            if f() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[cfg(unix)]
    #[test]
    fn screen_queries_bypass_input_backpressure() {
        let mut server = InjectServer::new().unwrap();
        let mut text = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        text.write_all(&server.addr().text_request(b"queued"))
            .unwrap();
        text.shutdown(Shutdown::Write).unwrap();
        assert!(eventually(|| server.accept()));
        assert!(eventually(|| {
            assert!(matches!(
                server.read_client_with_budget(0, 3),
                InjectResult::Pending
            ));
            server.clients[0].1.len() == TEXT_HEADER_LEN + 3
        }));
        assert_eq!(&server.clients[0].1[TEXT_HEADER_LEN..], b"que");
        assert!(server.pollable_clients(0).is_empty());

        let mut query = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        assert!(eventually(|| server.accept()));
        // Unclassified connections remain polled even before their first byte.
        assert_eq!(server.pollable_clients(0).len(), 1);
        query.write_all(&server.addr().screen_request()).unwrap();
        query.shutdown(Shutdown::Write).unwrap();
        assert!(eventually(|| matches!(
            server.read_client_with_budget(1, 0),
            InjectResult::Query(_)
        )));
        assert!(
            matches!(server.read_client_with_budget(0, 6), InjectResult::Inject(text) if text == "queued")
        );
    }

    #[test]
    fn completed_clients_can_be_drained_in_connection_order() {
        let mut server = InjectServer::new().unwrap();
        let mut first = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        first
            .write_all(&server.addr().text_request(b"text"))
            .unwrap();
        first.shutdown(Shutdown::Write).unwrap();
        let mut second = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        second
            .write_all(&server.addr().text_request(b"\r"))
            .unwrap();
        second.shutdown(Shutdown::Write).unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        while server.client_count() < 2 && Instant::now() < deadline {
            let _ = server.accept();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(server.client_count(), 2);

        let read_next = |server: &mut InjectServer| {
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                if let InjectResult::Inject(text) = server.read_client(0) {
                    break text;
                }
                assert!(Instant::now() < deadline, "client did not complete");
                thread::sleep(Duration::from_millis(5));
            }
        };
        assert_eq!(read_next(&mut server), "text");
        assert_eq!(read_next(&mut server), "\r");
    }

    /// Send `request` as one client and return what the server made of it,
    /// with the reply the client got.
    fn exchange(server: &mut InjectServer, request: &[u8]) -> (InjectResult, String) {
        let mut client = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        client.write_all(request).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        assert!(eventually(|| server.accept()));
        let mut result = InjectResult::Pending;
        assert!(eventually(|| {
            result = server.read_client(0);
            !matches!(result, InjectResult::Pending)
        }));
        assert_eq!(server.client_count(), 0);
        let mut reply = String::new();
        if matches!(result, InjectResult::Dropped) {
            client.read_to_string(&mut reply).unwrap();
        }
        (result, reply)
    }

    #[test]
    fn requests_with_the_token_are_served() {
        let mut server = InjectServer::new().unwrap();
        let addr = server.addr();
        let (result, _) = exchange(&mut server, &addr.text_request("héllo\n".as_bytes()));
        assert!(matches!(result, InjectResult::Inject(text) if text == "héllo"));
        let (result, _) = exchange(&mut server, &addr.screen_request());
        assert!(
            matches!(result, InjectResult::Query(query) if matches!(query.command, QueryCommand::Screen))
        );
    }

    #[test]
    fn requests_without_the_token_are_refused() {
        let mut server = InjectServer::new().unwrap();
        let token = server.addr().token.unwrap();
        let wrong = InjectAddr {
            port: 0,
            token: Some("0".repeat(token.len())),
        };
        let old = InjectAddr::default();
        let truncated = InjectAddr {
            port: 0,
            token: Some(token[..token.len() - 1].to_string()),
        };
        for request in [
            Vec::new(),
            old.text_request(b"rm -rf"),
            old.screen_request(),
            wrong.text_request(b"rm -rf"),
            wrong.screen_request(),
            truncated.text_request(b""),
            // One byte short, so the text's first byte stands in for it.
            truncated.text_request(b"\rtext"),
            truncated.screen_request(),
            format!("\0SCREEN {token}0").into_bytes(),
        ] {
            let (result, reply) = exchange(&mut server, &request);
            assert!(
                matches!(result, InjectResult::Dropped),
                "accepted {request:?}"
            );
            assert_eq!(reply, "error: unauthorized\n");
        }
    }

    #[test]
    fn requests_to_older_proxies_carry_no_token() {
        let old = InjectAddr::default();
        assert_eq!(old.text_request(b"hi"), b"hi");
        assert_eq!(old.screen_request(), b"\0SCREEN\n");
    }

    #[test]
    fn servers_do_not_share_tokens() {
        let (a, b) = (InjectServer::new().unwrap(), InjectServer::new().unwrap());
        assert_ne!(a.addr().token, b.addr().token);
    }
}
