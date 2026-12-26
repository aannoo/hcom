//! Program Resume Protocol (OSC 7577): tell the terminal to bring the agent
//! back with `hcom r <name>` after the terminal restarts.
//!
//! Spec: <https://www.superlogical.com/rex/docs/build/program-resume>
//!
//! hcom reports for the tool it wraps and keeps the token from it. A tool that
//! reported its own `claude --resume <id>` would come back without hcom.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest, Sha256};

/// Set by a supporting terminal in its first process's environment.
pub(super) const TOKEN_ENV: &str = "OSC7577_TOKEN";

pub(super) struct ResumeReporter {
    token: String,
    pid: u32,
    cwd: Option<String>,
    reported: Option<String>,
}

impl ResumeReporter {
    /// `None` when the terminal doesn't support the protocol, or when the
    /// agent lives in a non-default `HCOM_DIR`: the restored shell won't have
    /// it, and `hcom r` would look in `~/.hcom` for another agent or none.
    pub(super) fn from_env() -> Option<Self> {
        let token = std::env::var(TOKEN_ENV).ok().filter(|t| valid_token(t))?;
        if !uses_default_hcom_dir() {
            return None;
        }
        let cwd = std::env::current_dir()
            .ok()
            .map(|dir| dir.to_string_lossy().into_owned())
            .filter(|dir| dir.starts_with('/') && !has_control(dir));
        Some(Self {
            token,
            pid: std::process::id(),
            cwd,
            reported: None,
        })
    }

    /// The report for the agent shown as `display_name` (`tag-luna` or `luna`),
    /// or `None` when it was already sent or there is no agent name yet.
    ///
    /// It names the base name, which can't hold a `-`, so a trust rule can
    /// match it with `rex.match.id`.
    pub(super) fn report(&mut self, display_name: &str) -> Option<String> {
        let name = display_name.rsplit('-').next().unwrap_or_default();
        if !crate::identity::is_valid_base_name(name) || self.reported.as_deref() == Some(name) {
            return None;
        }
        let argv = ["hcom", "r", name]
            .iter()
            .map(|arg| STANDARD.encode(arg))
            .collect::<Vec<_>>()
            .join(",");
        let mut body = format!("pid={}:time={}:argv={argv}", self.pid, unix_now());
        if let Some(cwd) = &self.cwd {
            body.push_str(":cwd=");
            body.push_str(&STANDARD.encode(cwd));
        }
        self.reported = Some(name.to_string());
        Some(self.sign(body))
    }

    /// Withdraws the report. Only for an agent the user ended: when the
    /// terminal goes away the record is what brings the agent back.
    pub(super) fn clear(&self) -> Option<String> {
        self.reported.as_ref()?;
        Some(self.sign(format!("pid={}:time={}:clear=1", self.pid, unix_now())))
    }

    fn sign(&self, body: String) -> String {
        let mac = Sha256::digest(format!("{body}:{}", self.token));
        let mac: String = mac.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("\x1b]7577;{body}:mac={mac}\x1b\\")
    }
}

fn uses_default_hcom_dir() -> bool {
    let Some(default) = dirs::home_dir().map(|home| home.join(".hcom")) else {
        return false;
    };
    let canonical = |p: std::path::PathBuf| p.canonicalize().unwrap_or(p);
    canonical(crate::paths::hcom_dir()) == canonical(default)
}

fn valid_token(token: &str) -> bool {
    (22..=64).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reporter() -> ResumeReporter {
        ResumeReporter {
            token: "dummy-token-replace-me".into(),
            pid: 74877,
            cwd: None,
            reported: None,
        }
    }

    #[test]
    fn mac_matches_the_spec_example() {
        let report = reporter().sign("pid=74877:time=1795543200:clear=1".into());
        assert_eq!(
            report,
            "\x1b]7577;pid=74877:time=1795543200:clear=1\
             :mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
    }

    #[test]
    fn reports_hcom_r_once_per_name() {
        let mut reporter = reporter();
        reporter.cwd = Some("/home/user/src/project".into());
        let report = reporter.report("team-luna").unwrap();
        let body = report
            .strip_prefix("\x1b]7577;")
            .and_then(|r| r.strip_suffix("\x1b\\"))
            .unwrap();
        let (unsigned, mac) = body.rsplit_once(":mac=").unwrap();
        let argv = unsigned
            .split(':')
            .find_map(|p| p.strip_prefix("argv="))
            .unwrap();
        let argv: Vec<String> = argv
            .split(',')
            .map(|a| String::from_utf8(STANDARD.decode(a).unwrap()).unwrap())
            .collect();
        assert_eq!(argv, ["hcom", "r", "luna"]);
        assert!(unsigned.starts_with("pid=74877:time="));
        assert!(unsigned.ends_with(&format!(
            ":cwd={}",
            STANDARD.encode("/home/user/src/project")
        )));
        assert_eq!(mac.len(), 64);

        // A tag doesn't change the agent; a rebind to another name does.
        assert!(reporter.report("luna").is_none());
        assert!(reporter.report("team-nova").is_some());
        assert!(reporter.report("").is_none());
    }

    #[test]
    fn clear_needs_a_report_first() {
        let mut reporter = reporter();
        assert!(reporter.clear().is_none());
        reporter.report("luna");
        assert!(reporter.clear().unwrap().contains(":clear=1:mac="));
    }

    #[test]
    fn rejects_tokens_outside_the_spec() {
        assert!(valid_token("dummy-token-replace-me"));
        assert!(!valid_token("short"));
        assert!(!valid_token("has spaces in the token value"));
        assert!(!valid_token(&"a".repeat(65)));
    }
}
