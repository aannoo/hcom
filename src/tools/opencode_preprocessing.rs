//! OpenCode launch preprocessing — env and args for hcom integration.
//! Plugin management is handled separately in hooks/opencode.rs.

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

/// OpenCode 2 hosts plugins in a shared background service that never sees
/// hcom's launch env; `--standalone` runs a private server per launch instead.
const STANDALONE_FLAG: &str = "--standalone";
/// OpenCode 2's TUI has no `--fork`; the fork happens server-side instead.
const FORK_FLAG: &str = "--fork";
const SESSION_FLAG: &str = "--session";
/// OpenCode 2's TUI has no `--agent`/`--model`; the plugin applies them as the
/// server's defaults from these env vars.
const AGENT_FLAGS: &[&str] = &["--agent"];
const MODEL_FLAGS: &[&str] = &["--model", "-m"];
const AGENT_ENV: &str = "HCOM_OPENCODE_AGENT";
const MODEL_ENV: &str = "HCOM_OPENCODE_MODEL";
/// Read by hcom's plugin: the session to bind at startup.
pub(crate) const RESUME_SESSION_ENV: &str = "HCOM_RESUME_SESSION_ID";
const OPENCODE_2_MAJOR: u64 = 2;

/// Set `HCOM_NAME` (instance name for plugin diagnostics) before identity
/// binding. Auto-approve rules ride in the per-run config content instead
/// (see `hooks::opencode`): OpenCode 2 has no `OPENCODE_PERMISSION`.
pub fn preprocess_opencode_env(env: &mut HashMap<String, String>, instance_name: &str) {
    env.insert("HCOM_NAME".to_string(), instance_name.to_string());
}

/// Preprocess OpenCode launch args for OpenCode 2+: move `--agent`/`--model` into
/// `env`, fork a `--session <id> --fork` through the server API, then add `--standalone`.
pub fn preprocess_opencode_args(
    args: &[String],
    env: &mut HashMap<String, String>,
    cwd: &Path,
) -> Result<Vec<String>> {
    if !is_opencode_2() {
        return Ok(args.to_vec());
    }
    let (args, agent) = take_value_arg(args, AGENT_FLAGS)?;
    let (args, model) = take_value_arg(&args, MODEL_FLAGS)?;
    if let Some(ref model) = model {
        validate_model_arg(model)?;
    }
    reject_foreign_server(&args)?;
    for (key, value) in [(AGENT_ENV, agent), (MODEL_ENV, model)] {
        if let Some(value) = value {
            env.insert(key.to_string(), value);
        }
    }
    let server = [STANDALONE_FLAG.to_string()];
    let args = fork_session_server_side(&args, |id| fork_session(id, &server, cwd))?;
    let args = continue_as_session(&args, || last_session(&server, cwd));
    if let Some(id) = opened_session(&args) {
        env.insert(RESUME_SESSION_ENV.to_string(), id);
    }
    Ok(add_standalone(&args))
}

/// The existing session the TUI opens in. OpenCode reports no event for it until
/// its first prompt, so the plugin is told to bind it at startup.
fn opened_session(args: &[String]) -> Option<String> {
    args.iter().enumerate().rev().find_map(|(i, arg)| {
        let id = match arg.as_str() {
            SESSION_FLAG | "-s" => args.get(i + 1)?.as_str(),
            _ => arg.strip_prefix("--session=")?,
        };
        (!id.is_empty() && !id.starts_with('-')).then(|| id.to_string())
    })
}

/// Removes every `--flag value` / `--flag=value` for `flags`; returns the last value.
fn take_value_arg(args: &[String], flags: &[&str]) -> Result<(Vec<String>, Option<String>)> {
    let mut kept = Vec::with_capacity(args.len());
    let mut value = None;
    let mut tokens = args.iter().peekable();
    while let Some(token) = tokens.next() {
        if flags.contains(&token.as_str()) {
            let Some(next) = tokens.next_if(|next| !next.starts_with('-')) else {
                bail!("{token} needs a value");
            };
            if next.trim().is_empty() {
                bail!("{token} needs a value");
            }
            value = Some(next.clone());
        } else if let Some(inline) = flags
            .iter()
            .find_map(|flag| token.strip_prefix(&format!("{flag}=")))
        {
            if inline.trim().is_empty() {
                bail!("{token} needs a value");
            }
            value = Some(inline.to_string());
        } else {
            kept.push(token.clone());
        }
    }
    Ok((kept, value))
}

fn validate_model_arg(model: &str) -> Result<()> {
    let (provider, rest) = model.split_once('/').with_context(|| {
        format!("invalid OpenCode model '{model}': expected provider/model[#variant]")
    })?;
    let (model_id, variant) = match rest.split_once('#') {
        Some((id, variant)) => (id, Some(variant)),
        None => (rest, None),
    };
    if provider.is_empty()
        || provider.contains('#')
        || model_id.is_empty()
        || model.chars().any(char::is_whitespace)
        || variant.is_some_and(|variant| variant.is_empty() || variant.contains('#'))
    {
        bail!("invalid OpenCode model '{model}': expected provider/model[#variant]");
    }
    Ok(())
}

/// hcom's plugin comes from this launch's env (per-run), which only a server
/// hcom starts itself can see, so `--server <url>` would run without hooks.
fn reject_foreign_server(args: &[String]) -> Result<()> {
    if args
        .iter()
        .any(|arg| arg == "--server" || arg.starts_with("--server="))
    {
        bail!(
            "--server is not supported with hcom on OpenCode 2: an existing server never \
             loads hcom's plugin. Drop --server; hcom runs a private --standalone server."
        );
    }
    Ok(())
}

fn add_standalone(args: &[String]) -> Vec<String> {
    let mut result = args.to_vec();
    if !args.iter().any(|arg| arg == STANDALONE_FLAG) {
        result.insert(0, STANDALONE_FLAG.to_string());
    }
    result
}

/// Replaces `--session <id> --fork` with `--session <fork of id>`.
fn fork_session_server_side(
    args: &[String],
    fork: impl FnOnce(&str) -> Result<String>,
) -> Result<Vec<String>> {
    let Some(fork_at) = args.iter().position(|arg| arg == FORK_FLAG) else {
        return Ok(args.to_vec());
    };
    let Some(session_at) = args.iter().position(|arg| arg == SESSION_FLAG) else {
        bail!("{FORK_FLAG} needs {SESSION_FLAG} <id>");
    };
    let source = args
        .get(session_at + 1)
        .with_context(|| format!("{SESSION_FLAG} needs a session id"))?;
    let forked = fork(source)?;
    let mut result = args.to_vec();
    result[session_at + 1] = forked;
    result.remove(fork_at);
    Ok(result)
}

/// Replaces `--continue` with the `--session <id>` it stands for, so the plugin
/// knows which session to bind. Without one to continue, OpenCode decides.
fn continue_as_session(args: &[String], last: impl FnOnce() -> Option<String>) -> Vec<String> {
    let mut result = args.to_vec();
    if let Some(at) = args
        .iter()
        .position(|arg| arg == "--continue" || arg == "-c")
        && let Some(id) = last()
    {
        result.splice(at..=at, [SESSION_FLAG.to_string(), id]);
    }
    result
}

/// The session in `cwd` used last, subagents aside.
fn last_session(server: &[String], cwd: &Path) -> Option<String> {
    let response = opencode_api(server, cwd, &["GET", "/api/session?limit=100"])
        .inspect_err(|e| {
            crate::log::log_warn(
                "opencode",
                "opencode.last_session_failed",
                &format!("{e:#}"),
            )
        })
        .ok()?;
    pick_last_session(&response, &cwd.canonicalize().ok()?)
}

fn pick_last_session(response: &serde_json::Value, cwd: &Path) -> Option<String> {
    response["data"]
        .as_array()?
        .iter()
        .filter(|session| session["parentID"].is_null())
        .filter(|session| session["location"]["directory"].as_str().map(Path::new) == Some(cwd))
        .max_by_key(|session| session["time"]["updated"].as_i64())?["id"]
        .as_str()
        .map(str::to_string)
}

/// Forks on `server`, the one the launched TUI connects to.
fn fork_session(session_id: &str, server: &[String], cwd: &Path) -> Result<String> {
    let path = format!("/api/session/{session_id}/fork");
    let response = opencode_api(server, cwd, &["POST", &path, "--data", "{}"])
        .with_context(|| format!("opencode could not fork session {session_id}"))?;
    response["data"]["id"]
        .as_str()
        .map(str::to_string)
        .with_context(|| format!("opencode fork response has no session id: {response}"))
}

fn opencode_api(server: &[String], cwd: &Path, request: &[&str]) -> Result<serde_json::Value> {
    let output = crate::terminal::executable_command("opencode")
        .arg("api")
        .args(server)
        .args(request)
        .current_dir(cwd)
        .output()
        .context("could not run opencode api")?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    serde_json::from_slice(&output.stdout).context("opencode api response is not JSON")
}

fn parse_opencode_major_version(output: &str) -> Option<u64> {
    output
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find(|token| token.matches('.').count() >= 2)
        .and_then(|token| token.split('.').next()?.parse().ok())
}

pub(crate) fn is_opencode_2() -> bool {
    static CACHE: OnceLock<bool> = OnceLock::new();
    *CACHE.get_or_init(|| {
        let output = match crate::terminal::executable_command("opencode")
            .arg("--version")
            .output()
        {
            Ok(output) => output,
            Err(e) => {
                crate::log::log_warn(
                    "opencode",
                    "opencode.version_failed",
                    &format!("could not run opencode --version; assuming OpenCode 1: {e}"),
                );
                return false;
            }
        };
        parse_opencode_major_version(&String::from_utf8_lossy(&output.stdout))
            .is_some_and(|major| major >= OPENCODE_2_MAJOR)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preprocess_sets_hcom_name() {
        let mut env = HashMap::new();
        preprocess_opencode_env(&mut env, "nova");
        assert_eq!(env.get("HCOM_NAME").unwrap(), "nova");
    }

    #[test]
    fn test_preprocess_overwrites_existing() {
        let mut env = HashMap::new();
        env.insert("HCOM_NAME".to_string(), "old".to_string());
        preprocess_opencode_env(&mut env, "nova");
        assert_eq!(env.get("HCOM_NAME").unwrap(), "nova");
    }

    #[test]
    fn test_parse_opencode_major_version() {
        assert_eq!(parse_opencode_major_version("opencode v2.0.15\n"), Some(2));
        assert_eq!(parse_opencode_major_version("1.14.48"), Some(1));
        assert_eq!(parse_opencode_major_version("opencode"), None);
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn test_opened_session_reads_every_form_of_the_flag() {
        for args in [
            &["--session", "ses_1"][..],
            &["-s", "ses_1"],
            &["--session=ses_1"],
        ] {
            assert_eq!(opened_session(&strings(args)).as_deref(), Some("ses_1"));
        }
        let forked = fork_session_server_side(&strings(&["--session", "ses_1", "--fork"]), |_| {
            Ok("ses_fork".to_string())
        });
        assert_eq!(
            opened_session(&forked.unwrap()).as_deref(),
            Some("ses_fork")
        );
        for args in [&["--continue"][..], &["--session"], &["-s", "--prompt"]] {
            assert_eq!(opened_session(&strings(args)), None);
        }
    }

    #[test]
    fn test_continue_opens_the_last_main_session_of_the_directory() {
        let session = |id: &str, dir: &str, updated: i64, parent: Option<&str>| {
            serde_json::json!({"id": id, "parentID": parent, "time": {"updated": updated},
                "location": {"directory": dir}})
        };
        let response = serde_json::json!({"data": [
            session("ses_sub", "/work", 9, Some("ses_new")),
            session("ses_other", "/elsewhere", 8, None),
            session("ses_old", "/work", 1, None),
            session("ses_new", "/work", 7, None),
        ]});
        let last = |dir: &str| pick_last_session(&response, Path::new(dir));
        assert_eq!(last("/work").as_deref(), Some("ses_new"));
        assert_eq!(last("/empty"), None);
        assert_eq!(
            continue_as_session(&strings(&["-c", "--prompt", "hi"]), || last("/work")),
            ["--session", "ses_new", "--prompt", "hi"]
        );
        assert_eq!(
            continue_as_session(&strings(&["--continue"]), || None),
            ["--continue"]
        );
    }

    #[test]
    fn test_add_standalone() {
        assert_eq!(
            add_standalone(&strings(&["--model", "a/b"])),
            ["--standalone", "--model", "a/b"]
        );
    }

    #[test]
    fn test_reject_foreign_server() {
        assert!(reject_foreign_server(&strings(&["--server", "http://x"])).is_err());
        assert!(reject_foreign_server(&strings(&["--server=http://x"])).is_err());
        assert!(reject_foreign_server(&strings(&["--standalone"])).is_ok());
        assert!(reject_foreign_server(&strings(&["--model", "a/b"])).is_ok());
    }

    #[test]
    fn test_add_standalone_keeps_existing_flag() {
        let args = strings(&["--standalone", "--model", "a/b"]);
        assert_eq!(add_standalone(&args), args);
    }

    #[test]
    fn test_take_value_arg_removes_both_forms() {
        let args = strings(&["--agent", "qa", "--session", "ses_src", "-m=google/x"]);
        let (rest, agent) = take_value_arg(&args, AGENT_FLAGS).unwrap();
        assert_eq!(agent.as_deref(), Some("qa"));
        let (rest, model) = take_value_arg(&rest, MODEL_FLAGS).unwrap();
        assert_eq!(model.as_deref(), Some("google/x"));
        assert_eq!(rest, ["--session", "ses_src"]);
    }

    #[test]
    fn test_take_value_arg_absent() {
        let args = strings(&["--session", "ses_src"]);
        assert_eq!(
            take_value_arg(&args, AGENT_FLAGS).unwrap(),
            (args.clone(), None)
        );
    }

    #[test]
    fn test_take_value_arg_rejects_missing_value() {
        for args in [
            strings(&["--model", "--session", "ses_src"]),
            strings(&["--agent"]),
            strings(&["--model="]),
            strings(&["--agent="]),
            strings(&["--model", ""]),
            strings(&["--agent", " "]),
        ] {
            assert!(take_value_arg(&args, &["--model", "--agent"]).is_err());
        }
    }

    #[test]
    fn test_validate_model_arg() {
        for model in ["opencode/big-pickle", "anthropic/claude-sonnet-4-6#fast"] {
            assert!(validate_model_arg(model).is_ok());
        }
        for model in [
            "invalid",
            "/model",
            "provider/",
            "provider/model#",
            "provider/model#a#b",
            "provider#bad/model",
            "provider/model name",
        ] {
            assert!(validate_model_arg(model).is_err());
        }
    }

    #[test]
    fn test_fork_session_server_side_continues_the_fork() {
        let args = strings(&["--model", "a/b", "--session", "ses_src", "--fork"]);
        let forked = fork_session_server_side(&args, |id| {
            assert_eq!(id, "ses_src");
            Ok("ses_copy".to_string())
        })
        .unwrap();
        assert_eq!(forked, ["--model", "a/b", "--session", "ses_copy"]);
    }

    #[test]
    fn test_fork_session_server_side_leaves_plain_resume() {
        let args = strings(&["--session", "ses_src"]);
        let resumed = fork_session_server_side(&args, |_| panic!("no fork requested")).unwrap();
        assert_eq!(resumed, args);
    }

    #[test]
    fn test_fork_session_server_side_needs_a_session() {
        assert!(fork_session_server_side(&strings(&["--fork"]), |_| unreachable!()).is_err());
        let failed =
            fork_session_server_side(&strings(&["--session", "ses_src", "--fork"]), |_| {
                bail!("server down")
            });
        assert!(failed.is_err());
    }
}
