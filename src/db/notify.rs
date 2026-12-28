//! Notify endpoint registry helpers.
//!
//! Owns the `notify_endpoints` table — `(instance, kind, port)` rows that map
//! an instance to TCP ports the rest of the system can poke. Two protocol
//! families share this table:
//!
//! - **Wake endpoints** (kinds: `pty`, `hook`, `listen`, `listen_filter`,
//!   `events_wait`, `plugin`) — connect-and-close wakes a poll loop in the
//!   target process. See `crate::notify::WakeKind`.
//! - **Inject endpoint** (kind: `inject`) — bidirectional RPC for PTY input
//!   and screen queries. Lives in the same table for historical reasons; the
//!   protocol is unrelated to wake.

use anyhow::Result;
use rusqlite::params;

use super::HcomDb;
use crate::pty::inject::InjectAddr;
use crate::shared::time::now_epoch_f64;

const INJECT_TOKEN_PREFIX: &str = "inject_token:";

impl HcomDb {
    /// Register notify endpoint for PTY wake-ups
    ///
    /// Inserts or updates notify_endpoints table with (instance, kind='pty', port)
    pub fn register_notify_port(&self, name: &str, port: u16) -> Result<()> {
        self.upsert_notify_endpoint(name, "pty", port)
    }

    /// Register inject port for screen queries
    pub fn register_inject_port(&self, name: &str, inject: &InjectAddr) -> Result<()> {
        // The token first: a client that sees the port must find it.
        self.publish_inject_token(inject)?;
        self.upsert_notify_endpoint(name, "inject", inject.port)
    }

    /// Kept by port, so a renamed agent stays reachable and a new server that
    /// gets an old port number replaces the token.
    fn publish_inject_token(&self, inject: &InjectAddr) -> Result<()> {
        self.kv_set(
            &format!("{INJECT_TOKEN_PREFIX}{}", inject.port),
            inject.token.as_deref(),
        )
    }

    /// How to reach an instance's inject server, if it has one.
    pub fn get_inject_addr(&self, name: &str) -> Result<Option<InjectAddr>> {
        let Some(port) = self.get_notify_endpoint_port(name, "inject") else {
            return Ok(None);
        };
        let token = self.kv_get(&format!("{INJECT_TOKEN_PREFIX}{port}"))?;
        Ok(Some(InjectAddr { port, token }))
    }

    /// Delete notify endpoints for an instance
    pub fn delete_notify_endpoints(&self, name: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM notify_endpoints WHERE instance = ?",
            params![name],
        )?;
        Ok(())
    }

    /// Insert or update a notify endpoint with specific kind.
    /// Used by listen command to register listen/listen_filter endpoints.
    pub fn upsert_notify_endpoint(&self, name: &str, kind: &str, port: u16) -> Result<()> {
        let now = now_epoch_f64();

        self.conn.execute(
            "INSERT INTO notify_endpoints (instance, kind, port, updated_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(instance, kind) DO UPDATE SET
                 port = excluded.port,
                 updated_at = excluded.updated_at",
            params![name, kind, port as i64, now],
        )?;
        Ok(())
    }

    /// Re-register a PTY's `pty` + `inject` endpoints only while its instance
    /// row exists, so a delivery loop waking on its own stop can't recreate them.
    pub fn refresh_pty_endpoints(
        &self,
        name: &str,
        notify_port: u16,
        inject: &InjectAddr,
    ) -> Result<()> {
        let now = now_epoch_f64();
        let mut stmt = self.conn.prepare_cached(
            "INSERT INTO notify_endpoints (instance, kind, port, updated_at)
             SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM instances WHERE name = ?1)
             ON CONFLICT(instance, kind) DO UPDATE SET
                 port = excluded.port,
                 updated_at = excluded.updated_at",
        )?;
        stmt.execute(params![name, "pty", notify_port as i64, now])?;
        if stmt.execute(params![name, "inject", inject.port as i64, now])? > 0 {
            self.publish_inject_token(inject)?;
        }
        Ok(())
    }

    /// Delete PTY endpoints of missing instances not refreshed within `grace_secs`.
    pub fn prune_orphan_endpoints(&self, grace_secs: f64) -> Result<usize> {
        let pruned = self.conn.execute(
            "DELETE FROM notify_endpoints
             WHERE kind IN ('pty', 'inject')
               AND updated_at < ?
               AND instance NOT IN (SELECT name FROM instances)",
            params![now_epoch_f64() - grace_secs],
        )?;
        self.conn.execute(
            "DELETE FROM kv
             WHERE key >= 'inject_token:' AND key < 'inject_token;'
               AND NOT EXISTS (SELECT 1 FROM notify_endpoints
                               WHERE kind = 'inject' AND 'inject_token:' || port = kv.key)",
            [],
        )?;
        Ok(pruned)
    }

    /// Delete a specific notify endpoint by instance and kind.
    pub fn delete_notify_endpoint(&self, name: &str, kind: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM notify_endpoints WHERE instance = ? AND kind = ?",
            params![name, kind],
        )?;
        Ok(())
    }

    /// Port of an instance's endpoint of `kind`, if registered.
    pub fn get_notify_endpoint_port(&self, name: &str, kind: &str) -> Option<u16> {
        self.conn
            .query_row(
                "SELECT port FROM notify_endpoints WHERE instance = ? AND kind = ?",
                params![name, kind],
                |row| row.get::<_, i64>(0),
            )
            .ok()
            .and_then(|port| u16::try_from(port).ok())
            .filter(|port| *port > 0)
    }

    /// Check if any notify endpoint exists for an instance.
    pub fn has_notify_endpoint(&self, name: &str) -> bool {
        self.conn
            .query_row(
                "SELECT 1 FROM notify_endpoints WHERE instance = ? LIMIT 1",
                params![name],
                |_| Ok(()),
            )
            .is_ok()
    }

    /// Check whether a notify endpoint of a specific `kind` exists for an
    /// instance. `kind='plugin'` is registered only when a plugin-driven tool
    /// (pi/omp) has bound its extension — a rendering-independent proof that the
    /// interactive TUI is up, used as a launch-readiness signal where the
    /// on-screen ready pattern is theme/preset dependent.
    pub fn has_notify_endpoint_kind(&self, name: &str, kind: &str) -> bool {
        self.conn
            .query_row(
                "SELECT 1 FROM notify_endpoints WHERE instance = ? AND kind = ? LIMIT 1",
                params![name, kind],
                |_| Ok(()),
            )
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{cleanup_test_db, setup_full_test_db};
    use super::InjectAddr;

    fn addr(port: u16, token: &str) -> InjectAddr {
        InjectAddr {
            port,
            token: Some(token.to_string()),
        }
    }

    #[test]
    fn test_register_inject_port_inserts() {
        let (db, db_path) = setup_full_test_db();

        db.register_inject_port("test", &addr(5555, "a")).unwrap();

        let port: i64 = db
            .conn
            .query_row(
                "SELECT port FROM notify_endpoints WHERE instance = 'test' AND kind = 'inject'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(port, 5555);

        cleanup_test_db(db_path);
    }

    #[test]
    fn test_register_inject_port_upserts() {
        let (db, db_path) = setup_full_test_db();

        db.register_inject_port("test", &addr(5555, "a")).unwrap();
        db.register_inject_port("test", &addr(6666, "b")).unwrap();

        let port: i64 = db
            .conn
            .query_row(
                "SELECT port FROM notify_endpoints WHERE instance = 'test' AND kind = 'inject'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(port, 6666);

        // Should be exactly one row
        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM notify_endpoints WHERE instance = 'test'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        cleanup_test_db(db_path);
    }

    #[test]
    fn test_refresh_pty_endpoints_skips_missing_instance_and_prune_clears_orphans() {
        let (db, db_path) = setup_full_test_db();
        let count = |name: &str| -> i64 {
            db.conn
                .query_row(
                    "SELECT COUNT(*) FROM notify_endpoints WHERE instance = ?",
                    [name],
                    |r| r.get(0),
                )
                .unwrap()
        };

        // A stopped instance's delivery loop must not resurrect its endpoints.
        db.refresh_pty_endpoints("gone", 5555, &addr(5556, "gone"))
            .unwrap();
        assert_eq!(count("gone"), 0);
        assert_eq!(db.kv_get("inject_token:5556").unwrap(), None);

        db.conn
            .execute(
                "INSERT INTO instances (name, created_at) VALUES ('live', 1000.0)",
                [],
            )
            .unwrap();
        db.refresh_pty_endpoints("live", 6665, &addr(6666, "live"))
            .unwrap();
        assert_eq!(count("live"), 2);

        // Pre-existing orphans: pruned only once past the grace window, and
        // only PTY kinds.
        db.register_notify_port("orphan", 7777).unwrap();
        db.upsert_notify_endpoint("orphan", "listen", 7778).unwrap();
        db.register_inject_port("dead", &addr(8888, "dead"))
            .unwrap();
        assert_eq!(db.prune_orphan_endpoints(60.0).unwrap(), 0);
        let token_of = |name: &str| db.get_inject_addr(name).unwrap().and_then(|a| a.token);
        assert_eq!(token_of("dead").as_deref(), Some("dead"));
        db.delete_notify_endpoints("dead").unwrap();
        assert_eq!(db.prune_orphan_endpoints(-1.0).unwrap(), 1);
        assert_eq!(count("orphan"), 1);
        assert_eq!(count("live"), 2);
        assert_eq!(token_of("live").as_deref(), Some("live"));
        assert_eq!(db.kv_get("inject_token:8888").unwrap(), None);

        // A proxy from before tokens that got a port someone else had.
        let old = InjectAddr {
            port: 6666,
            token: None,
        };
        db.refresh_pty_endpoints("live", 6665, &old).unwrap();
        assert_eq!(token_of("live"), None);

        cleanup_test_db(db_path);
    }
}
