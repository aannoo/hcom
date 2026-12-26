//! hcom's Vibe plugin (`$VIBE_HOME/plugins/hcom/`) and the env that turns it on.
//!
//! Vibe has no per-run hooks flag, so the hooks are installed as a plugin of
//! hcom's own instead of rows in the user's `hooks.toml`. The plugin is off by
//! default and each launch enables it through `VIBE_ENABLED_PLUGINS`, so a plain
//! `vibe` never runs hcom.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::hooks::common::SAFE_HCOM_COMMANDS;
use crate::hooks::runtime::{LaunchCtx, file_is_hcom_owned};

const PLUGIN_NAME: &str = "hcom";
const HOOK_TIMEOUT_SECS: u32 = 30;
/// First line of the plugin's `hooks.toml`; marks the plugin as hcom's.
const HOOKS_HEADER: &str = "# Managed by hcom (`hcom hooks remove vibe` deletes this plugin).";

/// `(Vibe hook type, hcom hook command, match)`.
///
/// `main` keeps subagent turns out of `pre_agent`. Tool hooks match tool names
/// only, so the handlers tell subagents apart by session. Vibe never fires the
/// other types for a subagent.
pub(crate) const VIBE_HOOK_COMMANDS: &[(&str, &str, Option<&str>)] = &[
    ("session_start", "vibe-sessionstart", None),
    ("pre_agent", "vibe-preagent", Some("main")),
    ("pre_tool", "vibe-pretool", None),
    ("post_tool", "vibe-posttool", None),
    ("notification", "vibe-notification", None),
    ("session_end", "vibe-sessionend", None),
];

/// Vibe's data root as a launch from here would set it: the configured
/// `VIBE_HOME` (see [`configured_vibe_home`]), default `~/.vibe`.
pub(crate) fn vibe_config_dir() -> PathBuf {
    configured_vibe_home().unwrap_or_else(|| crate::runtime_env::tool_home().join(".vibe"))
}

/// `VIBE_HOME` with the launcher's precedence: a non-empty value in
/// `~/.hcom/env` wins over the process env. A relative value is made absolute
/// against the current dir, which is where a launch from here resolves it.
pub(crate) fn configured_vibe_home() -> Option<PathBuf> {
    let env_file = crate::config::load_env_extras(&crate::paths::hcom_path(&["env"]));
    let value = env_file
        .get("VIBE_HOME")
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| std::env::var("VIBE_HOME").ok().filter(|v| !v.is_empty()))?;
    let path = PathBuf::from(value);
    Some(std::path::absolute(&path).unwrap_or(path))
}

/// The Vibe home the launched child will use: `VIBE_HOME` from the effective
/// launch env (relative to the launch dir), else `~/.vibe`.
fn launch_vibe_home(ctx: &LaunchCtx) -> PathBuf {
    ctx.path_var("VIBE_HOME")
        .unwrap_or_else(|| ctx.home().join(".vibe"))
}

fn plugin_dir(vibe_home: &Path) -> PathBuf {
    vibe_home.join("plugins").join(PLUGIN_NAME)
}

pub fn get_vibe_plugin_path() -> PathBuf {
    plugin_dir(&vibe_config_dir())
}

fn manifest_path(dir: &Path) -> PathBuf {
    dir.join("plugin.json")
}

fn hooks_path(dir: &Path) -> PathBuf {
    dir.join("ai.mistral.vibe").join("hooks.toml")
}

fn render_manifest() -> String {
    let manifest = json!({
        "$schema": "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json",
        "name": PLUGIN_NAME,
        "version": "1.0.0",
        "description": "Connects Vibe agents launched by hcom. hcom turns it on per launch.",
        "homepage": "https://github.com/aannoo/hcom",
        "extensions": {
            "ai.mistral.vibe": {
                "schemaVersion": 1,
                "displayName": "hcom",
                "defaultEnabled": false,
            }
        }
    });
    format!("{manifest:#}\n")
}

pub(super) fn render_hooks() -> String {
    let prefix = crate::runtime_env::build_hcom_command();
    let mut out = format!("{HOOKS_HEADER}\n");
    for (hook_type, command, matcher) in VIBE_HOOK_COMMANDS {
        let command = toml_edit::Value::from(format!("{prefix} {command}"));
        out.push_str(&format!(
            "\n[[hooks]]\nname = \"{hook_type}\"\ntype = \"{hook_type}\"\ncommand = {command}\ntimeout = {HOOK_TIMEOUT_SECS}\n"
        ));
        if let Some(matcher) = matcher {
            out.push_str(&format!("match = \"{matcher}\"\n"));
        }
    }
    out
}

/// hcom's plugin at any version, not a user's own plugin named `hcom`.
fn is_hcom_owned(dir: &Path) -> std::io::Result<bool> {
    file_is_hcom_owned(&hooks_path(dir), |text| text.starts_with(HOOKS_HEADER))
}

fn is_current(dir: &Path) -> bool {
    let matches = |path: PathBuf, expected: String| {
        std::fs::read_to_string(path).is_ok_and(|text| text == expected)
    };
    matches(hooks_path(dir), render_hooks()) && matches(manifest_path(dir), render_manifest())
}

pub(super) fn install_at(vibe_home: &Path) -> Result<()> {
    let dir = plugin_dir(vibe_home);
    if is_current(&dir) {
        return Ok(());
    }
    let hooks = hooks_path(&dir);
    if !is_hcom_owned(&dir)? && (manifest_path(&dir).exists() || hooks.exists()) {
        bail!(
            "{} is another plugin named {PLUGIN_NAME}; move it away",
            dir.display()
        );
    }
    let hooks_dir = hooks.parent().unwrap_or(&dir);
    std::fs::create_dir_all(hooks_dir)
        .with_context(|| format!("cannot create {}", hooks_dir.display()))?;
    // The manifest goes last: without it Vibe ignores the directory.
    for (path, content) in [
        (hooks, render_hooks()),
        (manifest_path(&dir), render_manifest()),
    ] {
        crate::paths::atomic_write_io(&path, &content)
            .with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(())
}

/// Delete hcom's files, then the directories they leave empty.
pub(super) fn remove_at(vibe_home: &Path) -> Result<bool> {
    let dir = plugin_dir(vibe_home);
    if !is_hcom_owned(&dir)? {
        return Ok(false);
    }
    // The ownership marker goes last, so a failed removal can be retried.
    for path in [manifest_path(&dir), hooks_path(&dir)] {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("cannot delete {}", path.display()));
            }
            _ => {}
        }
    }
    let _ = std::fs::remove_dir(dir.join("ai.mistral.vibe"));
    let _ = std::fs::remove_dir(&dir);
    Ok(true)
}

/// Launch path: make sure the launch's Vibe home has the current plugin.
pub fn ensure_installed(ctx: &LaunchCtx) -> Result<()> {
    install_at(&launch_vibe_home(ctx)).context("Failed to install hcom's Vibe plugin")
}

/// `hcom hooks add vibe`. Approval of hcom commands is per launch
/// ([`launch_env`]), so there are no permissions to install.
pub fn try_setup_vibe_plugin() -> Result<()> {
    install_at(&vibe_config_dir())
}

pub fn verify_vibe_plugin_installed() -> bool {
    is_current(&get_vibe_plugin_path())
}

/// Remove the plugin from every Vibe home hcom may have installed into: `~/.vibe`,
/// `$VIBE_HOME` and a `VIBE_HOME` set in `~/.hcom/env`.
pub fn remove_vibe_plugin() -> Result<bool> {
    let mut homes = crate::runtime_env::tool_config_cleanup_dirs(".vibe", "VIBE_HOME");
    let configured = vibe_config_dir();
    if crate::runtime_env::hook_cleanup_allowed(&configured) && !homes.contains(&configured) {
        homes.push(configured);
    }
    let mut removed = false;
    let mut errors = Vec::new();
    for home in homes {
        match remove_at(&home) {
            Ok(done) => removed |= done,
            Err(error) => errors.push(error),
        }
    }
    crate::hooks::runtime::collect_errors(errors)?;
    Ok(removed)
}

/// Config overrides for one launch: turn the plugin on, and let Vibe's shell
/// tools run hcom's own commands unasked when `auto_approve` is on.
///
/// Vibe adds both lists to the ones in the user's config files. A value the
/// caller already set in the env is kept and extended.
pub(crate) fn launch_env(ctx: &LaunchCtx) -> Vec<(String, String)> {
    let mut env = vec![extended_list(
        ctx,
        "VIBE_ENABLED_PLUGINS",
        &[PLUGIN_NAME.to_string()],
        true,
    )];
    // Vibe matches an entry against the start of a command, at a word boundary.
    let prefix = crate::runtime_env::build_hcom_command();
    let commands: Vec<String> = SAFE_HCOM_COMMANDS
        .iter()
        .map(|command| format!("{prefix} {command}"))
        .collect();
    let shells: &[&str] = if cfg!(windows) {
        &["GIT_BASH", "POWERSHELL"]
    } else {
        &["BASH"]
    };
    for shell in shells {
        let key = format!("VIBE_TOOLS__{shell}__ALLOWLIST_EXTRA");
        // With auto_approve off, only a value inherited from another launch
        // needs changing.
        if ctx.auto_approve || ctx.var(&key).is_some() {
            env.push(extended_list(ctx, &key, &commands, ctx.auto_approve));
        }
    }
    env
}

/// `key`'s JSON list from the launch env without hcom's `entries`, which are
/// added back when `include` is set. Vibe ignores a value that is not a JSON
/// list, so replacing one loses nothing.
fn extended_list(
    ctx: &LaunchCtx,
    key: &str,
    entries: &[String],
    include: bool,
) -> (String, String) {
    let mut list: Vec<String> = ctx
        .var(key)
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or_default();
    list.retain(|item| !entries.contains(item));
    if include {
        list.extend(entries.iter().cloned());
    }
    (key.to_string(), json!(list).to_string())
}
