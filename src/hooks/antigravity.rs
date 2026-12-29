use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::bootstrap::BOOTSTRAP_MARKER;
use crate::hooks::settings_file::{SettingsFile, SettingsFileError};
use crate::transcript::antigravity::CHECKPOINT_TYPE;

#[derive(Debug, thiserror::Error)]
pub enum VerifyFailReason {
    #[error("hooks.json settings unreadable or empty")]
    SettingsUnreadableOrEmpty,
    #[error("agy permissions missing or incomplete in: {0}")]
    PermissionsMissing(PathBuf),
    #[error("hooks.json missing 'hcom-lifecycle' group key")]
    HcomLifecycleKeyMissing,
    #[error("hook event '{0}' missing or empty")]
    HookEventMissing(String),
    #[error("hcom hook command '{cmd_suffix}' not found under event '{event}'")]
    HookCommandMissing { event: String, cmd_suffix: String },
    #[error("event '{0}': hcom entry has 'type' != \"command\"")]
    HookTypeFieldNotCommand(String),
    #[error("event '{event}' name mismatch: expected {expected:?}, got {actual:?}")]
    HookNameMismatch {
        event: String,
        expected: String,
        actual: String,
    },
    #[error("event '{event}' matcher mismatch: expected {expected:?}, got {actual:?}")]
    HookMatcherMismatch {
        event: String,
        expected: String,
        actual: String,
    },
    #[error("event '{event}' has no numeric 'timeout' field (canonical)")]
    HookTimeoutMissing { event: String },
    #[error("duplicate hcom hook entry for event '{0}'")]
    HookDuplicated(String),
}

#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error("existing hooks.json at {} could not be read: {source}", path.display())]
    ExistingReadFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("existing hooks.json at {} is not valid JSON: {source}", path.display())]
    ExistingParseFailed {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("existing hooks.json at {} must be a JSON object", path.display())]
    ExistingRootNotObject { path: PathBuf },
    #[error(transparent)]
    SettingsFile(#[from] SettingsFileError),
    #[error("JSON serialization failed: {0}")]
    SerializationFailed(#[from] serde_json::Error),
    #[error("atomic write to {} failed: {source}", path.display())]
    AtomicWriteFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("post-write verify failed for {}: {reason}", path.display())]
    PostWriteVerifyFailed {
        path: PathBuf,
        #[source]
        reason: VerifyFailReason,
    },
}

/// Resolve the path to the Antigravity `hooks.json` file.
/// Under the split-config design, this resides at `~/.gemini/config/hooks.json`.
pub fn get_antigravity_hooks_path() -> PathBuf {
    antigravity_hooks_path(&crate::runtime_env::gemini_family_config_dir())
}

fn antigravity_hooks_path(gemini_dir: &Path) -> PathBuf {
    gemini_dir.join("config").join("hooks.json")
}

/// Shell wrapper for a single hcom hook subcommand (`gemini-beforeagent`, etc.).
///
/// `fallback_json` is echoed to stdout when hcom is missing, before exiting 0.
/// agy requires a `decision` JSON response on PreToolUse and Stop; PostToolUse and
/// PostInvocation accept an empty body.
///
/// The fallback is delivered base64-encoded and piped through `base64 -d` so the
/// JSON's quotes (and any apostrophes) survive the nested `sh -c '...'` pass —
/// naive interpolation gets stripped or mis-tokenized by the inner shell.
///
fn hook_sh_cmd(hcom_cmd: &str, subcmd: &str, fallback_json: &str) -> String {
    let bin = hcom_cmd.split_whitespace().next().unwrap_or("hcom");
    if cfg!(windows) {
        let invoke = format!("set \"ANTIGRAVITY_AGENT=1\" && {hcom_cmd} {subcmd}");
        if fallback_json.is_empty() {
            return format!("where {bin} >nul 2>nul && ({invoke}) || exit /b 0");
        }
        return format!(
            "where {bin} >nul 2>nul && ({invoke}) || (echo {fallback_json} & exit /b 0)"
        );
    }
    if fallback_json.is_empty() {
        format!(
            "sh -c 'command -v {bin} >/dev/null 2>&1 && ANTIGRAVITY_AGENT=1 exec {hcom_cmd} {subcmd} || exit 0'"
        )
    } else {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(fallback_json.as_bytes());
        format!(
            "sh -c 'command -v {bin} >/dev/null 2>&1 && ANTIGRAVITY_AGENT=1 exec {hcom_cmd} {subcmd} || {{ printf %s {b64} | base64 -d; exit 0; }}'"
        )
    }
}

/// PreInvocation sessionstart: invoke hcom before every model call. Idempotent
/// via `name_announced`: the bootstrap is injected once, then again only after
/// [`bootstrap_compacted`].
fn hook_sessionstart_cmd(hcom_cmd: &str) -> String {
    hook_sh_cmd(hcom_cmd, "gemini-sessionstart", "")
}

/// Whether agy compacted the conversation since hcom's bootstrap last entered it.
///
/// Compaction writes a `CHECKPOINT` step in place of everything before it.
pub(crate) fn bootstrap_compacted(transcript: &Path) -> bool {
    let Ok(file) = std::fs::File::open(transcript) else {
        return false;
    };
    let mut compacted = false;
    for line in std::io::BufRead::lines(std::io::BufReader::new(file)).map_while(Result::ok) {
        // Parsing every step of a long conversation before each model call would
        // be wasteful; only these two kinds matter.
        let checkpoint = line.contains(CHECKPOINT_TYPE);
        if !checkpoint && !line.contains(BOOTSTRAP_MARKER) {
            continue;
        }
        let Ok(step) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match step.get("type").and_then(Value::as_str) {
            Some(CHECKPOINT_TYPE) => compacted = true,
            // The model and the user can quote the bootstrap; only an injected
            // step counts.
            Some("SYSTEM_MESSAGE" | "EPHEMERAL_MESSAGE") if line.contains(BOOTSTRAP_MARKER) => {
                compacted = false;
            }
            _ => {}
        }
    }
    compacted
}

/// Try to set up Antigravity hooks in `hooks.json`.
/// Reads existing hooks.json, merges "hcom-lifecycle" group, and preserves all other keys.
pub fn try_setup_antigravity_hooks(include_permissions: bool) -> Result<(), SetupError> {
    let hooks_path = get_antigravity_hooks_path();
    if let Some(parent) = hooks_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Load existing hooks or initialize an empty map
    let mut hooks_root = if hooks_path.exists() {
        let content = std::fs::read_to_string(&hooks_path).map_err(|source| {
            SetupError::ExistingReadFailed {
                path: hooks_path.clone(),
                source,
            }
        })?;
        let value: Value =
            serde_json::from_str(&content).map_err(|source| SetupError::ExistingParseFailed {
                path: hooks_path.clone(),
                source,
            })?;
        value
            .as_object()
            .cloned()
            .ok_or_else(|| SetupError::ExistingRootNotObject {
                path: hooks_path.clone(),
            })?
    } else {
        serde_json::Map::new()
    };

    let hcom_cmd = crate::runtime_env::build_hcom_command();

    // Fallback JSON constants for hooks where agy requires a decision response when
    // hcom is missing. PreToolUse needs `{"decision":"allow"}`; Stop needs a decision
    // field where any value other than "continue" allows the stop. PostToolUse and the
    // *Invocation lifecycle hooks accept an empty body.
    const ALLOW_JSON: &str = "{\"decision\":\"allow\"}";

    // 15s timeout: agy default is 30s; 5s was tight under cold-start + busy sqlite
    // on slower machines / CI. 15s leaves margin without leaving a stuck hook
    // blocking the agent turn for half a minute.
    const HOOK_TIMEOUT_SEC: u64 = 15;

    let hcom_lifecycle = json!({
        "PreInvocation": [
            {
                "name": "hcom-sessionstart",
                "type": "command",
                "command": hook_sessionstart_cmd(&hcom_cmd),
                "timeout": HOOK_TIMEOUT_SEC,
                "description": "Initialize hcom session"
            },
            {
                "name": "hcom-beforeagent",
                "type": "command",
                "command": hook_sh_cmd(&hcom_cmd, "gemini-beforeagent", ""),
                "timeout": HOOK_TIMEOUT_SEC,
                "description": "Deliver pending messages"
            }
        ],
        "PostInvocation": [
            {
                "name": "hcom-afteragent",
                "type": "command",
                "command": hook_sh_cmd(&hcom_cmd, "gemini-afteragent", ""),
                "timeout": HOOK_TIMEOUT_SEC,
                "description": "Signal ready for messages"
            }
        ],
        "Stop": [
            {
                "name": "hcom-sessionend",
                "type": "command",
                "command": hook_sh_cmd(&hcom_cmd, "gemini-sessionend", ALLOW_JSON),
                "timeout": HOOK_TIMEOUT_SEC,
                "description": "Disconnect from hcom"
            }
        ],
        "PreToolUse": [
            {
                "matcher": ".*",
                "hooks": [
                    {
                        "name": "hcom-beforetool",
                        "type": "command",
                        "command": hook_sh_cmd(&hcom_cmd, "gemini-beforetool", ALLOW_JSON),
                        "timeout": HOOK_TIMEOUT_SEC,
                        "description": "Track tool execution"
                    }
                ]
            }
        ],
        "PostToolUse": [
            {
                "matcher": ".*",
                "hooks": [
                    {
                        "name": "hcom-aftertool",
                        "type": "command",
                        "command": hook_sh_cmd(&hcom_cmd, "gemini-aftertool", ""),
                        "timeout": HOOK_TIMEOUT_SEC,
                        "description": "Deliver messages after tools"
                    }
                ]
            }
        ]
    });

    hooks_root.insert("hcom-lifecycle".to_string(), hcom_lifecycle);

    // Agy stores permissions in its own settings.json under `permissions.allow`
    // using `command(...)` rules (not the gemini-cli TOML policy engine).
    // Edited in memory first, so a settings.json that can't be edited leaves
    // both files as they were, and saved once hooks.json is written.
    let settings = edit_antigravity_permissions(include_permissions)?;

    let json_str = serde_json::to_string_pretty(&Value::Object(hooks_root))
        .map_err(SetupError::SerializationFailed)?;

    crate::paths::atomic_write_io(&hooks_path, &json_str).map_err(|e| {
        SetupError::AtomicWriteFailed {
            path: hooks_path.clone(),
            source: e,
        }
    })?;
    if let Some(settings) = settings {
        settings.save()?;
    }

    verify_hooks_at(&hooks_path, include_permissions).map_err(|reason| {
        SetupError::PostWriteVerifyFailed {
            path: hooks_path,
            reason,
        }
    })?;

    Ok(())
}

/// Verify if Antigravity hooks are correctly installed.
pub fn verify_antigravity_hooks_installed(check_permissions: bool) -> bool {
    verify_hooks_at(&get_antigravity_hooks_path(), check_permissions).is_ok()
}

/// Cleanly remove the `"hcom-lifecycle"` group key from `hooks.json` and
/// strip hcom permission rules from `~/.gemini/antigravity-cli/settings.json`.
/// Preserves other hooks.json keys, and removes the file if no other keys remain.
///
/// Returns true only when BOTH the hooks cleanup and the permission cleanup
/// succeed. Permission cleanup is attempted unconditionally \u2014 even when
/// hooks.json is missing, unreadable, or invalid \u2014 so a partially broken
/// install does not leave stale `command(hcom ...)` allow-rules behind.
pub fn remove_antigravity_hooks() -> bool {
    antigravity_cleanup_dirs().iter().fold(true, |ok, dir| {
        let hooks_ok = remove_hooks_lifecycle_block_at(&antigravity_hooks_path(dir));
        let permissions_ok = remove_antigravity_permissions_at(&antigravity_settings_path(dir));
        hooks_ok && permissions_ok && ok
    })
}

/// Strip just the `"hcom-lifecycle"` block from hooks.json. Returns true on
/// success, including the "file absent" case. Does not touch permissions.
fn remove_hooks_lifecycle_block_at(path: &Path) -> bool {
    if !path.exists() {
        return true;
    }
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return false,
    };
    let mut val: Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let obj = match val.as_object_mut() {
        Some(o) => o,
        None => return false,
    };
    obj.remove("hcom-lifecycle");
    if obj.is_empty() {
        return std::fs::remove_file(path).is_ok();
    }
    let json_str = match serde_json::to_string_pretty(&Value::Object(obj.clone())) {
        Ok(s) => s,
        Err(_) => return false,
    };
    crate::paths::atomic_write_io(path, &json_str).is_ok()
}

fn verify_hooks_at(path: &Path, check_permissions: bool) -> Result<(), VerifyFailReason> {
    if !path.exists() {
        return Err(VerifyFailReason::SettingsUnreadableOrEmpty);
    }
    let content =
        std::fs::read_to_string(path).map_err(|_| VerifyFailReason::SettingsUnreadableOrEmpty)?;
    let val: Value =
        serde_json::from_str(&content).map_err(|_| VerifyFailReason::SettingsUnreadableOrEmpty)?;
    let root = val
        .as_object()
        .ok_or(VerifyFailReason::SettingsUnreadableOrEmpty)?;

    let lifecycle = root
        .get("hcom-lifecycle")
        .and_then(|v| v.as_object())
        .ok_or(VerifyFailReason::HcomLifecycleKeyMissing)?;

    // Check PreInvocation
    let pre_invocation = lifecycle
        .get("PreInvocation")
        .and_then(|v| v.as_array())
        .ok_or_else(|| VerifyFailReason::HookEventMissing("PreInvocation".to_string()))?;

    let mut found_sessionstart = false;
    let mut found_beforeagent = false;
    for hook in pre_invocation {
        let hook_obj = hook.as_object().ok_or_else(|| {
            VerifyFailReason::HookTypeFieldNotCommand("PreInvocation".to_string())
        })?;
        let name = hook_obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let command = hook_obj
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let hook_type = hook_obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

        if hook_type != "command" {
            return Err(VerifyFailReason::HookTypeFieldNotCommand(
                "PreInvocation".to_string(),
            ));
        }
        if hook_obj.get("timeout").and_then(|v| v.as_u64()).is_none() {
            return Err(VerifyFailReason::HookTimeoutMissing {
                event: "PreInvocation".to_string(),
            });
        }

        if name == "hcom-sessionstart" {
            if found_sessionstart {
                return Err(VerifyFailReason::HookDuplicated(
                    "PreInvocation".to_string(),
                ));
            }
            if !command.contains("gemini-sessionstart")
                || crate::hooks::runtime::uses_legacy_uvx(command)
            {
                return Err(VerifyFailReason::HookCommandMissing {
                    event: "PreInvocation".to_string(),
                    cmd_suffix: "gemini-sessionstart".to_string(),
                });
            }
            found_sessionstart = true;
        } else if name == "hcom-beforeagent" {
            if found_beforeagent {
                return Err(VerifyFailReason::HookDuplicated(
                    "PreInvocation".to_string(),
                ));
            }
            if !command.contains("gemini-beforeagent")
                || crate::hooks::runtime::uses_legacy_uvx(command)
            {
                return Err(VerifyFailReason::HookCommandMissing {
                    event: "PreInvocation".to_string(),
                    cmd_suffix: "gemini-beforeagent".to_string(),
                });
            }
            found_beforeagent = true;
        }
    }
    if !found_sessionstart {
        return Err(VerifyFailReason::HookCommandMissing {
            event: "PreInvocation".to_string(),
            cmd_suffix: "gemini-sessionstart".to_string(),
        });
    }
    if !found_beforeagent {
        return Err(VerifyFailReason::HookCommandMissing {
            event: "PreInvocation".to_string(),
            cmd_suffix: "gemini-beforeagent".to_string(),
        });
    }

    // Check PostInvocation
    let post_invocation = lifecycle
        .get("PostInvocation")
        .and_then(|v| v.as_array())
        .ok_or_else(|| VerifyFailReason::HookEventMissing("PostInvocation".to_string()))?;
    let mut found_afteragent = false;
    for hook in post_invocation {
        let hook_obj = hook.as_object().ok_or_else(|| {
            VerifyFailReason::HookTypeFieldNotCommand("PostInvocation".to_string())
        })?;
        let name = hook_obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let command = hook_obj
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let hook_type = hook_obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

        if hook_type != "command" {
            return Err(VerifyFailReason::HookTypeFieldNotCommand(
                "PostInvocation".to_string(),
            ));
        }
        if hook_obj.get("timeout").and_then(|v| v.as_u64()).is_none() {
            return Err(VerifyFailReason::HookTimeoutMissing {
                event: "PostInvocation".to_string(),
            });
        }

        if name == "hcom-afteragent" {
            if found_afteragent {
                return Err(VerifyFailReason::HookDuplicated(
                    "PostInvocation".to_string(),
                ));
            }
            if !command.contains("gemini-afteragent")
                || crate::hooks::runtime::uses_legacy_uvx(command)
            {
                return Err(VerifyFailReason::HookCommandMissing {
                    event: "PostInvocation".to_string(),
                    cmd_suffix: "gemini-afteragent".to_string(),
                });
            }
            found_afteragent = true;
        }
    }
    if !found_afteragent {
        return Err(VerifyFailReason::HookCommandMissing {
            event: "PostInvocation".to_string(),
            cmd_suffix: "gemini-afteragent".to_string(),
        });
    }

    // Check Stop
    let stop = lifecycle
        .get("Stop")
        .and_then(|v| v.as_array())
        .ok_or_else(|| VerifyFailReason::HookEventMissing("Stop".to_string()))?;
    let mut found_sessionend = false;
    for hook in stop {
        let hook_obj = hook
            .as_object()
            .ok_or_else(|| VerifyFailReason::HookTypeFieldNotCommand("Stop".to_string()))?;
        let name = hook_obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let command = hook_obj
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let hook_type = hook_obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

        if hook_type != "command" {
            return Err(VerifyFailReason::HookTypeFieldNotCommand(
                "Stop".to_string(),
            ));
        }
        if hook_obj.get("timeout").and_then(|v| v.as_u64()).is_none() {
            return Err(VerifyFailReason::HookTimeoutMissing {
                event: "Stop".to_string(),
            });
        }

        if name == "hcom-sessionend" {
            if found_sessionend {
                return Err(VerifyFailReason::HookDuplicated("Stop".to_string()));
            }
            if !command.contains("gemini-sessionend")
                || crate::hooks::runtime::uses_legacy_uvx(command)
            {
                return Err(VerifyFailReason::HookCommandMissing {
                    event: "Stop".to_string(),
                    cmd_suffix: "gemini-sessionend".to_string(),
                });
            }
            found_sessionend = true;
        }
    }
    if !found_sessionend {
        return Err(VerifyFailReason::HookCommandMissing {
            event: "Stop".to_string(),
            cmd_suffix: "gemini-sessionend".to_string(),
        });
    }

    // Check PreToolUse
    let pre_tool_use = lifecycle
        .get("PreToolUse")
        .and_then(|v| v.as_array())
        .ok_or_else(|| VerifyFailReason::HookEventMissing("PreToolUse".to_string()))?;
    let mut found_beforetool = false;
    for matcher_val in pre_tool_use {
        let matcher_obj = matcher_val
            .as_object()
            .ok_or_else(|| VerifyFailReason::HookTypeFieldNotCommand("PreToolUse".to_string()))?;
        let matcher_pattern = matcher_obj
            .get("matcher")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if matcher_pattern != ".*" {
            return Err(VerifyFailReason::HookMatcherMismatch {
                event: "PreToolUse".to_string(),
                expected: ".*".to_string(),
                actual: matcher_pattern.to_string(),
            });
        }
        let hooks_arr = matcher_obj
            .get("hooks")
            .and_then(|v| v.as_array())
            .ok_or_else(|| VerifyFailReason::HookTypeFieldNotCommand("PreToolUse".to_string()))?;
        for hook in hooks_arr {
            let hook_obj = hook.as_object().ok_or_else(|| {
                VerifyFailReason::HookTypeFieldNotCommand("PreToolUse".to_string())
            })?;
            let name = hook_obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let command = hook_obj
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let hook_type = hook_obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

            if hook_type != "command" {
                return Err(VerifyFailReason::HookTypeFieldNotCommand(
                    "PreToolUse".to_string(),
                ));
            }
            if hook_obj.get("timeout").and_then(|v| v.as_u64()).is_none() {
                return Err(VerifyFailReason::HookTimeoutMissing {
                    event: "PreToolUse".to_string(),
                });
            }

            if name == "hcom-beforetool" {
                if found_beforetool {
                    return Err(VerifyFailReason::HookDuplicated("PreToolUse".to_string()));
                }
                if !command.contains("gemini-beforetool")
                    || crate::hooks::runtime::uses_legacy_uvx(command)
                {
                    return Err(VerifyFailReason::HookCommandMissing {
                        event: "PreToolUse".to_string(),
                        cmd_suffix: "gemini-beforetool".to_string(),
                    });
                }
                found_beforetool = true;
            }
        }
    }
    if !found_beforetool {
        return Err(VerifyFailReason::HookCommandMissing {
            event: "PreToolUse".to_string(),
            cmd_suffix: "gemini-beforetool".to_string(),
        });
    }

    // Check PostToolUse
    let post_tool_use = lifecycle
        .get("PostToolUse")
        .and_then(|v| v.as_array())
        .ok_or_else(|| VerifyFailReason::HookEventMissing("PostToolUse".to_string()))?;
    let mut found_aftertool = false;
    for matcher_val in post_tool_use {
        let matcher_obj = matcher_val
            .as_object()
            .ok_or_else(|| VerifyFailReason::HookTypeFieldNotCommand("PostToolUse".to_string()))?;
        let matcher_pattern = matcher_obj
            .get("matcher")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if matcher_pattern != ".*" {
            return Err(VerifyFailReason::HookMatcherMismatch {
                event: "PostToolUse".to_string(),
                expected: ".*".to_string(),
                actual: matcher_pattern.to_string(),
            });
        }
        let hooks_arr = matcher_obj
            .get("hooks")
            .and_then(|v| v.as_array())
            .ok_or_else(|| VerifyFailReason::HookTypeFieldNotCommand("PostToolUse".to_string()))?;
        for hook in hooks_arr {
            let hook_obj = hook.as_object().ok_or_else(|| {
                VerifyFailReason::HookTypeFieldNotCommand("PostToolUse".to_string())
            })?;
            let name = hook_obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let command = hook_obj
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let hook_type = hook_obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

            if hook_type != "command" {
                return Err(VerifyFailReason::HookTypeFieldNotCommand(
                    "PostToolUse".to_string(),
                ));
            }
            if hook_obj.get("timeout").and_then(|v| v.as_u64()).is_none() {
                return Err(VerifyFailReason::HookTimeoutMissing {
                    event: "PostToolUse".to_string(),
                });
            }

            if name == "hcom-aftertool" {
                if found_aftertool {
                    return Err(VerifyFailReason::HookDuplicated("PostToolUse".to_string()));
                }
                if !command.contains("gemini-aftertool")
                    || crate::hooks::runtime::uses_legacy_uvx(command)
                {
                    return Err(VerifyFailReason::HookCommandMissing {
                        event: "PostToolUse".to_string(),
                        cmd_suffix: "gemini-aftertool".to_string(),
                    });
                }
                found_aftertool = true;
            }
        }
    }
    if !found_aftertool {
        return Err(VerifyFailReason::HookCommandMissing {
            event: "PostToolUse".to_string(),
            cmd_suffix: "gemini-aftertool".to_string(),
        });
    }

    // Check permissions in agy settings.json
    if check_permissions {
        let settings_path = get_antigravity_settings_path();
        if !antigravity_permissions_complete(&settings_path) {
            return Err(VerifyFailReason::PermissionsMissing(settings_path));
        }
    }

    Ok(())
}

/// Path to the Antigravity CLI's settings.json (under `~/.gemini/antigravity-cli/`).
fn get_antigravity_settings_path() -> PathBuf {
    antigravity_settings_path(&crate::runtime_env::gemini_family_config_dir())
}

fn antigravity_settings_path(gemini_dir: &Path) -> PathBuf {
    gemini_dir.join("antigravity-cli").join("settings.json")
}

fn antigravity_cleanup_dirs() -> Vec<PathBuf> {
    crate::runtime_env::gemini_family_cleanup_dirs()
}

/// The allow-rules hcom needs: its safe commands, and its own folder, which
/// agy's sandbox otherwise hides from those commands.
fn antigravity_permission_rules() -> Vec<String> {
    let hcom_dir = crate::paths::hcom_dir();
    let mut rules = vec![format!("write_file({})", hcom_dir.display())];
    for prefix in &["hcom", "uvx hcom"] {
        for cmd in crate::hooks::common::SAFE_HCOM_COMMANDS {
            rules.push(format!("command({} {})", prefix, cmd));
        }
    }
    rules
}

/// Add or remove hcom's rules in `~/.gemini/antigravity-cli/settings.json`.
/// Returns the file to save, or `None` when it needs no change.
fn edit_antigravity_permissions(include: bool) -> Result<Option<SettingsFile>, SettingsFileError> {
    let path = get_antigravity_settings_path();
    let mut settings = SettingsFile::load(&path)?;
    let changed = if include {
        add_permission_rules(&mut settings.root, &path)?
    } else {
        remove_permission_rules(&mut settings.root)
    };
    Ok(changed.then_some(settings))
}

/// Merge hcom permission rules into `permissions.allow`. Preserves any other
/// keys and pre-existing entries. Returns whether anything changed.
fn add_permission_rules(
    root: &mut serde_json::Map<String, Value>,
    path: &Path,
) -> Result<bool, SettingsFileError> {
    let wrong_type = |key, expected| SettingsFileError::WrongType {
        path: path.to_path_buf(),
        key,
        expected,
    };

    let allow = root
        .entry("permissions")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| wrong_type("permissions", "a JSON object"))?
        .entry("allow")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| wrong_type("permissions.allow", "an array"))?;

    let mut existing: std::collections::HashSet<String> = allow
        .iter()
        .filter_map(|v| v.as_str().map(|s| s.to_string()))
        .collect();
    let before = allow.len();
    for rule in antigravity_permission_rules() {
        if existing.insert(rule.clone()) {
            allow.push(json!(rule));
        }
    }
    Ok(allow.len() != before)
}

/// Remove hcom rules from agy settings.json. Leaves the file otherwise untouched.
fn remove_antigravity_permissions_at(path: &Path) -> bool {
    let Ok(mut settings) = SettingsFile::load(path) else {
        return false;
    };
    !remove_permission_rules(&mut settings.root) || settings.save().is_ok()
}

/// Remove hcom rules from `permissions.allow`. Cleans `permissions.allow` and
/// `permissions` if they become empty. Returns whether anything changed.
fn remove_permission_rules(root: &mut serde_json::Map<String, Value>) -> bool {
    let wanted: std::collections::HashSet<String> =
        antigravity_permission_rules().into_iter().collect();

    let mut changed = false;
    if let Some(permissions) = root.get_mut("permissions").and_then(|v| v.as_object_mut()) {
        if let Some(allow) = permissions.get_mut("allow").and_then(|v| v.as_array_mut()) {
            let before = allow.len();
            allow.retain(|v| v.as_str().is_none_or(|s| !wanted.contains(s)));
            if allow.len() != before {
                changed = true;
            }
            if allow.is_empty() {
                permissions.remove("allow");
                changed = true;
            }
        }
        if permissions.is_empty() {
            root.remove("permissions");
            changed = true;
        }
    }
    changed
}

/// Check that every hcom rule we install is present in agy settings.json.
fn antigravity_permissions_complete(path: &Path) -> bool {
    let Ok(settings) = SettingsFile::load(path) else {
        return false;
    };
    let Some(allow) = settings
        .root
        .get("permissions")
        .and_then(|p| p.get("allow"))
        .and_then(|a| a.as_array())
    else {
        return false;
    };
    let installed: std::collections::HashSet<&str> =
        allow.iter().filter_map(|v| v.as_str()).collect();
    antigravity_permission_rules()
        .iter()
        .all(|rule| installed.contains(rule.as_str()))
}

/// agy Stop payloads that end a turn but not the session (do not soft-stop).
const AGY_TURN_END_REASONS: &[&str] = &["NO_TOOL_CALL", "NO_TOOL_CALLS"];

/// Antigravity Stop stdin uses `terminationReason`, not Gemini's `reason`.
pub(crate) fn sessionend_reason(raw: &Value) -> String {
    raw.get("terminationReason")
        .or_else(|| raw.get("reason"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "closed".to_string())
}

/// True when agy Stop is turn-end only (session continues), not tab/process teardown.
pub(crate) fn stop_should_skip_soft_finalize(raw: &Value) -> bool {
    if raw.get("fullyIdle").and_then(|v| v.as_bool()) == Some(true) {
        return true;
    }
    let reason = raw
        .get("terminationReason")
        .or_else(|| raw.get("reason"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    AGY_TURN_END_REASONS.contains(&reason.to_ascii_uppercase().as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::test_helpers::{EnvGuard, isolated_test_env};
    use serial_test::serial;

    fn antigravity_test_env() -> (tempfile::TempDir, PathBuf, PathBuf, EnvGuard) {
        let (dir, _hcom_dir, test_home, guard) = isolated_test_env();
        let hooks_path = test_home.join(".gemini").join("config").join("hooks.json");
        (dir, test_home, hooks_path, guard)
    }

    #[test]
    #[serial]
    fn test_setup_creates_all_lifecycle_hooks() {
        let (_dir, _test_home, hooks_path, _guard) = antigravity_test_env();

        assert!(!hooks_path.exists());
        try_setup_antigravity_hooks(false).unwrap();
        assert!(hooks_path.exists());

        // Verify with the validation function
        assert!(verify_antigravity_hooks_installed(false));
    }

    #[test]
    #[serial]
    fn test_setup_preserves_other_groups() {
        let (_dir, _test_home, hooks_path, _guard) = antigravity_test_env();

        // Write a pre-existing custom group
        if let Some(parent) = hooks_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let pre_existing = json!({
            "guard-shell": {
                "PreToolUse": [
                    {
                        "matcher": "run_command",
                        "hooks": [
                            {
                                "name": "guard-shell",
                                "type": "command",
                                "command": "python3 guard.py",
                                "description": "some description",
                                "timeout": 2000
                            }
                        ]
                    }
                ]
            }
        });
        std::fs::write(
            &hooks_path,
            serde_json::to_string_pretty(&pre_existing).unwrap(),
        )
        .unwrap();

        // Setup antigravity hooks
        try_setup_antigravity_hooks(false).unwrap();

        // Read back and verify both exist
        let content = std::fs::read_to_string(&hooks_path).unwrap();
        let root: Value = serde_json::from_str(&content).unwrap();

        assert!(root.get("hcom-lifecycle").is_some());
        assert_eq!(
            root["guard-shell"]["PreToolUse"][0]["hooks"][0]["name"],
            "guard-shell"
        );
    }

    #[test]
    #[serial]
    fn test_setup_idempotent() {
        let (_dir, _test_home, hooks_path, _guard) = antigravity_test_env();

        try_setup_antigravity_hooks(false).unwrap();
        let content1 = std::fs::read_to_string(&hooks_path).unwrap();

        try_setup_antigravity_hooks(false).unwrap();
        let content2 = std::fs::read_to_string(&hooks_path).unwrap();

        assert_eq!(content1, content2);
        assert!(verify_antigravity_hooks_installed(false));
    }

    #[test]
    #[serial]
    fn legacy_uvx_hooks_are_replaced_and_removed() {
        let (_dir, _test_home, path, _guard) = antigravity_test_env();
        try_setup_antigravity_hooks(false).unwrap();
        let legacy = std::fs::read_to_string(&path)
            .unwrap()
            .replace("hcom ", "uvx hcom ");
        std::fs::write(&path, &legacy).unwrap();
        assert!(!verify_antigravity_hooks_installed(false));
        try_setup_antigravity_hooks(false).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("uvx"));
        std::fs::write(&path, legacy).unwrap();
        assert!(remove_antigravity_hooks());
        assert!(!path.exists());
    }

    #[test]
    #[serial]
    fn test_remove_only_hcom_lifecycle() {
        let (_dir, _test_home, hooks_path, _guard) = antigravity_test_env();

        // Setup hooks
        try_setup_antigravity_hooks(false).unwrap();
        assert!(verify_antigravity_hooks_installed(false));

        // Remove hooks
        assert!(remove_antigravity_hooks());
        assert!(!hooks_path.exists()); // Since it was the only group, the file is deleted.

        // Write with multiple groups
        if let Some(parent) = hooks_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let pre_existing = json!({
            "guard-shell": {
                "PreToolUse": []
            }
        });
        std::fs::write(
            &hooks_path,
            serde_json::to_string_pretty(&pre_existing).unwrap(),
        )
        .unwrap();

        try_setup_antigravity_hooks(false).unwrap();
        assert!(remove_antigravity_hooks());

        assert!(hooks_path.exists());
        let content = std::fs::read_to_string(&hooks_path).unwrap();
        let root: Value = serde_json::from_str(&content).unwrap();
        assert!(root.get("hcom-lifecycle").is_none());
        assert!(root.get("guard-shell").is_some());
    }

    #[test]
    #[serial]
    fn test_remove_also_strips_hcom_permissions() {
        let (_dir, test_home, _hooks_path, _guard) = antigravity_test_env();

        // Install hooks WITH permissions
        try_setup_antigravity_hooks(true).unwrap();
        assert!(verify_antigravity_hooks_installed(true));

        // Check permissions were written
        let settings_path = test_home
            .join(".gemini")
            .join("antigravity-cli")
            .join("settings.json");
        assert!(
            settings_path.exists(),
            "settings.json should exist after install"
        );
        let content = std::fs::read_to_string(&settings_path).unwrap();
        let val: Value = serde_json::from_str(&content).unwrap();
        let allow = val["permissions"]["allow"].as_array().unwrap();
        assert!(
            !allow.is_empty(),
            "hcom rules should be present after install"
        );
        let own_folder = format!("write_file({})", crate::paths::hcom_dir().display());
        assert!(allow.contains(&json!(own_folder)), "{allow:?}");

        // Remove hooks — should also strip hcom permissions
        assert!(remove_antigravity_hooks());

        // Permissions should now be gone
        if settings_path.exists() {
            let content2 = std::fs::read_to_string(&settings_path).unwrap();
            let val2: Value = serde_json::from_str(&content2).unwrap();
            // permissions key should be absent, or allow should not contain hcom rules
            let has_hcom_rules = val2
                .get("permissions")
                .and_then(|p| p.get("allow"))
                .and_then(|a| a.as_array())
                .map(|arr| {
                    arr.iter()
                        .any(|v| v.as_str().is_some_and(|s| s.contains("hcom")))
                })
                .unwrap_or(false);
            assert!(!has_hcom_rules, "hcom permission rules should be removed");
        }
    }

    #[test]
    #[serial]
    fn test_setup_keeps_comments_in_settings() {
        let (_dir, _test_home, _hooks_path, _guard) = antigravity_test_env();
        let settings_path = get_antigravity_settings_path();
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        let text = r#"{
  // mine
  "permissions": {
    "allow": [
      "command(git status)" // safe
    ]
  }
}
"#;
        std::fs::write(&settings_path, text).unwrap();

        try_setup_antigravity_hooks(true).unwrap();
        assert!(verify_antigravity_hooks_installed(true));
        let installed = std::fs::read_to_string(&settings_path).unwrap();
        assert!(installed.contains("// mine") && installed.contains("// safe"));

        assert!(remove_antigravity_hooks());
        let removed = std::fs::read_to_string(&settings_path).unwrap();
        assert!(removed.contains("// mine") && removed.contains("command(git status)"));
        assert!(!removed.contains("hcom"), "{removed}");
    }

    #[test]
    #[serial]
    fn test_setup_leaves_unusable_settings_alone() {
        for text in [
            r#"{"theme": "dark",}"#,
            r#"{"theme": "dark""#,
            r#"["dark"]"#,
            r#"{"permissions": "none"}"#,
            r#"{"permissions": {"allow": "none"}}"#,
        ] {
            let (_dir, _test_home, hooks_path, _guard) = antigravity_test_env();
            let settings_path = get_antigravity_settings_path();
            std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
            std::fs::write(&settings_path, text).unwrap();

            let err = try_setup_antigravity_hooks(true).unwrap_err().to_string();
            assert!(err.contains(&settings_path.display().to_string()), "{err}");
            assert_eq!(std::fs::read_to_string(&settings_path).unwrap(), text);
            assert!(!hooks_path.exists());
        }
    }

    #[test]
    #[serial]
    fn test_setup_without_permissions_reports_unparsable_settings() {
        let (_dir, _test_home, hooks_path, _guard) = antigravity_test_env();
        let settings_path = get_antigravity_settings_path();
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        let text = r#"{"permissions": {"allow": ["command(hcom send)"]},}"#;
        std::fs::write(&settings_path, text).unwrap();

        let err = try_setup_antigravity_hooks(false).unwrap_err().to_string();
        assert!(err.contains(&settings_path.display().to_string()), "{err}");
        assert_eq!(std::fs::read_to_string(&settings_path).unwrap(), text);
        assert!(!hooks_path.exists());
    }

    #[test]
    #[serial]
    fn test_setup_adds_no_permissions_when_hooks_write_fails() {
        let (_dir, _test_home, hooks_path, _guard) = antigravity_test_env();
        let settings_path = get_antigravity_settings_path();
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(&settings_path, r#"{"theme": "dark"}"#).unwrap();
        // A file where the hooks directory belongs, so hooks.json can't be written.
        std::fs::write(hooks_path.parent().unwrap(), "").unwrap();

        assert!(try_setup_antigravity_hooks(true).is_err());
        assert_eq!(
            std::fs::read_to_string(&settings_path).unwrap(),
            r#"{"theme": "dark"}"#
        );
    }

    #[test]
    #[serial]
    fn test_verify_detects_missing_hooks() {
        let (_dir, _test_home, _hooks_path, _guard) = antigravity_test_env();
        // File doesn't exist
        assert!(!verify_antigravity_hooks_installed(false));
    }

    #[test]
    fn test_hook_sh_cmd_includes_subcmd_and_hcom() {
        let cmd = hook_sh_cmd("hcom gemini-beforeagent", "gemini-beforeagent", "");
        assert!(cmd.contains("gemini-beforeagent"));
        if cfg!(windows) {
            assert!(cmd.contains("where hcom"));
            assert!(!cmd.contains("sh -c"));
        } else {
            assert!(cmd.contains("command -v hcom"));
        }
        assert!(cmd.contains("ANTIGRAVITY_AGENT=1"));
        assert!(cmd.contains("hcom gemini-beforeagent"));
    }

    #[test]
    fn test_hook_sh_cmd_with_fallback_uses_base64_pipeline() {
        let cmd = hook_sh_cmd("hcom", "gemini-beforetool", "{\"decision\":\"allow\"}");
        assert!(cmd.contains("gemini-beforetool"));
        if cfg!(windows) {
            assert!(cmd.contains("echo {\"decision\":\"allow\"}"));
        } else {
            assert!(cmd.contains("base64 -d"));
        }
    }

    #[test]
    fn test_hook_sh_cmd_without_fallback_exits_zero_only() {
        let cmd = hook_sh_cmd("hcom", "gemini-afteragent", "");
        // no printf/echo when fallback is empty
        assert!(!cmd.contains("printf"));
        assert!(!cmd.contains("base64"));
        assert!(cmd.contains(if cfg!(windows) { "exit /b 0" } else { "exit 0" }));
    }

    /// Actually execute the generated command with a missing binary and confirm
    /// the fallback JSON survives the inner shell pass (no quote stripping).
    #[cfg(unix)]
    #[test]
    fn test_hook_sh_cmd_fallback_emits_valid_json_when_bin_missing() {
        use std::process::Command;
        // Reference an obviously-missing binary so the `||` fallback branch fires.
        let cmd = hook_sh_cmd(
            "definitely_missing_hcom_xyz123",
            "gemini-beforetool",
            "{\"decision\":\"allow\"}",
        );
        let out = Command::new("sh").arg("-c").arg(&cmd).output().unwrap();
        assert!(
            out.status.success(),
            "shell exited non-zero: {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!("fallback stdout is not valid JSON: stdout={stdout:?} err={e}")
        });
        assert_eq!(
            parsed.get("decision").and_then(|v| v.as_str()),
            Some("allow")
        );
    }

    /// Same but with an apostrophe in the fallback to exercise the inner-quote escape.
    #[cfg(unix)]
    #[test]
    fn test_hook_sh_cmd_fallback_handles_apostrophe_in_payload() {
        use std::process::Command;
        let payload = "{\"reason\":\"don't allow\"}";
        let cmd = hook_sh_cmd(
            "definitely_missing_hcom_xyz123",
            "gemini-beforetool",
            payload,
        );
        let out = Command::new("sh").arg("-c").arg(&cmd).output().unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8(out.stdout).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!("fallback stdout is not valid JSON: stdout={stdout:?} err={e}")
        });
        assert_eq!(
            parsed.get("reason").and_then(|v| v.as_str()),
            Some("don't allow")
        );
    }

    #[test]
    fn test_sessionstart_cmd_invokes_hcom_with_env() {
        let cmd = hook_sessionstart_cmd("hcom");
        assert!(cmd.contains("gemini-sessionstart"));
        assert!(cmd.contains("ANTIGRAVITY_AGENT=1"));
        // Lockfile machinery removed — sessionstart is idempotent via name_announced.
        assert!(!cmd.contains("mkdir"));
        assert!(!cmd.contains("parent_pid="));
    }

    #[test]
    #[serial]
    fn test_setup_rejects_invalid_existing_hooks_json() {
        let (_dir, _test_home, hooks_path, _guard) = antigravity_test_env();
        std::fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
        std::fs::write(&hooks_path, "{not json").unwrap();

        let err = try_setup_antigravity_hooks(false).unwrap_err();
        assert!(matches!(err, SetupError::ExistingParseFailed { .. }));
    }

    #[test]
    #[serial]
    fn test_setup_rejects_non_object_existing_hooks_json() {
        let (_dir, _test_home, hooks_path, _guard) = antigravity_test_env();
        std::fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
        std::fs::write(&hooks_path, "[]").unwrap();

        let err = try_setup_antigravity_hooks(false).unwrap_err();
        assert!(matches!(err, SetupError::ExistingRootNotObject { .. }));
    }

    #[test]
    #[serial]
    fn test_remove_reports_invalid_existing_hooks_json() {
        let (_dir, _test_home, hooks_path, _guard) = antigravity_test_env();
        std::fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
        std::fs::write(&hooks_path, "{not json").unwrap();

        assert!(!remove_antigravity_hooks());
    }

    #[test]
    #[serial]
    fn test_remove_continues_after_invalid_hooks_json() {
        let _guard = EnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let workspace = dir.path().join("workspace");
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("HCOM_DIR", workspace.join(".hcom"));
            std::env::remove_var("GEMINI_CLI_HOME");
        }
        let gemini_dirs = [home.join(".gemini"), workspace.join(".gemini")];
        for gemini_dir in &gemini_dirs {
            let hooks = antigravity_hooks_path(gemini_dir);
            let settings = antigravity_settings_path(gemini_dir);
            std::fs::create_dir_all(hooks.parent().unwrap()).unwrap();
            std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
            std::fs::write(&hooks, "{not json").unwrap();
            std::fs::write(
                &settings,
                r#"{"permissions": {"allow": ["command(hcom send)", "custom"]}}"#,
            )
            .unwrap();
        }

        assert!(!remove_antigravity_hooks());

        for gemini_dir in &gemini_dirs {
            let settings = SettingsFile::load(&antigravity_settings_path(gemini_dir)).unwrap();
            assert_eq!(settings.root["permissions"]["allow"], json!(["custom"]));
        }
    }

    #[test]
    #[serial]
    fn test_remove_cleans_default_and_active_hcom_dir_local_paths() {
        let _guard = EnvGuard::new();
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let workspace = dir.path().join("workspace");
        std::fs::create_dir_all(&home).unwrap();
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("HCOM_DIR", workspace.join(".hcom"));
            std::env::remove_var("GEMINI_CLI_HOME");
        }
        let gemini_dirs = [home.join(".gemini"), workspace.join(".gemini")];
        for gemini_dir in &gemini_dirs {
            let hooks = antigravity_hooks_path(gemini_dir);
            let settings = antigravity_settings_path(gemini_dir);
            std::fs::create_dir_all(hooks.parent().unwrap()).unwrap();
            std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
            std::fs::write(
                &hooks,
                serde_json::to_string_pretty(&json!({
                    "hcom-lifecycle": {},
                    "custom": true
                }))
                .unwrap(),
            )
            .unwrap();
            std::fs::write(
                &settings,
                serde_json::to_string_pretty(&json!({
                    "permissions": {
                        "allow": ["command(hcom send)", "custom"]
                    }
                }))
                .unwrap(),
            )
            .unwrap();
        }

        assert!(remove_antigravity_hooks());

        for gemini_dir in gemini_dirs {
            let hooks: Value = serde_json::from_str(
                &std::fs::read_to_string(antigravity_hooks_path(&gemini_dir)).unwrap(),
            )
            .unwrap();
            assert_eq!(hooks, json!({ "custom": true }));
            let settings: Value = serde_json::from_str(
                &std::fs::read_to_string(antigravity_settings_path(&gemini_dir)).unwrap(),
            )
            .unwrap();
            assert_eq!(settings["permissions"]["allow"], json!(["custom"]));
        }
    }

    #[test]
    fn test_sessionend_reason_from_termination_reason() {
        let raw = json!({
            "terminationReason": "USER_CANCEL",
            "fullyIdle": true
        });
        assert_eq!(sessionend_reason(&raw), "user_cancel");
        assert!(stop_should_skip_soft_finalize(&raw));
    }

    #[test]
    fn test_sessionend_reason_defaults_closed() {
        let raw = json!({ "fullyIdle": false });
        assert_eq!(sessionend_reason(&raw), "closed");
        assert!(!stop_should_skip_soft_finalize(&raw));
    }

    #[test]
    fn test_no_tool_call_skips_soft_finalize_when_not_fully_idle() {
        let raw = json!({
            "terminationReason": "NO_TOOL_CALL",
            "fullyIdle": false
        });
        assert!(stop_should_skip_soft_finalize(&raw));
    }

    #[test]
    fn test_real_teardown_does_not_skip_on_unknown_reason() {
        let raw = json!({
            "terminationReason": "USER_CLOSED",
            "fullyIdle": false
        });
        assert!(!stop_should_skip_soft_finalize(&raw));
    }
}
