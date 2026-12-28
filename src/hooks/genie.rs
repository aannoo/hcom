//! Genie accepts one named settings layer, rather than Codex's `-c` overrides.
//! Only hcom launches select the generated layer; config.toml is never changed.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::runtime::{
    LaunchCtx, PerRunAdapter, RuntimeInjection, insert_before_separator, take_flag_values,
};

const HEADER: &str = "# Managed by hcom; remove with hcom hooks remove genie.\n";

pub fn home() -> PathBuf {
    let extras = crate::config::load_env_extras(&crate::paths::hcom_path(&["env"]));
    extras
        .get("GENIE_HOME")
        .filter(|s| !s.is_empty())
        .cloned()
        .or_else(|| std::env::var("GENIE_HOME").ok().filter(|s| !s.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::runtime_env::tool_home().join(".genie"))
}

/// The home of the Genie process that fired a hook, which `--env` may have set.
pub fn home_for_hook(ctx: &crate::shared::context::HcomContext) -> PathBuf {
    match ctx.raw_env.get("GENIE_HOME").filter(|s| !s.is_empty()) {
        Some(value) => ctx.cwd.join(value),
        None => home(),
    }
}

/// Genie only reads layers from its own home, and the layer carries the bootstrap, so the
/// launcher writes it with [`launch_args`] once the agent has its name.
pub static PER_RUN: PerRunAdapter = PerRunAdapter {
    prepare: |ctx| {
        let errors = validate_args(&ctx.args);
        if !errors.is_empty() {
            bail!("{}", errors.join("\n"));
        }
        Ok(RuntimeInjection {
            args: ctx.args.clone(),
            env: Vec::new(),
        })
    },
    cleanup_legacy: |_| Ok(()),
    ensure_permissions: None,
    managed_value_flags: &[],
    strip_legacy_args: None,
};

fn read_table(path: &Path) -> Result<toml::Table> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            toml::from_str(&text).with_context(|| format!("Invalid Genie layer {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(toml::Table::new()),
        Err(e) => Err(e).with_context(|| format!("Cannot read {}", path.display())),
    }
}

// Settings tables merge recursively; hook event arrays append instead of replacing.
fn merge(base: &mut toml::Table, layer: toml::Table, hooks: bool) -> Result<()> {
    for (key, value) in layer {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(old)), toml::Value::Table(new)) => {
                merge(old, new, hooks || key == "hooks")?
            }
            (Some(toml::Value::Array(old)), toml::Value::Array(new)) if hooks => old.extend(new),
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
    Ok(())
}

pub fn validate_args(args: &[String]) -> Vec<String> {
    let mut errors = Vec::new();
    for (index, arg) in args.iter().take_while(|s| s.as_str() != "--").enumerate() {
        if arg.starts_with("-c") || arg == "--config" || arg.starts_with("--config=") {
            errors.push(
                "Genie Code does not accept -c/--config overrides; use a named -p settings layer"
                    .to_string(),
            );
        }
        if (index == 0 && arg == "exec") || arg == "--json" {
            errors.push(
                "hcom genie manages the terminal; use --headless for background launches"
                    .to_string(),
            );
        }
    }
    errors
}

pub fn launch_args(
    ctx: &LaunchCtx,
    bootstrap: &str,
    system_prompt: Option<&str>,
) -> Result<Vec<String>> {
    let errors = validate_args(&ctx.args);
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }
    let root = ctx
        .path_var("GENIE_HOME")
        .unwrap_or_else(|| ctx.home().join(".genie"));
    let mut args = Vec::new();
    let mut options = true;
    for arg in &ctx.args {
        if arg == "--" {
            options = false;
        }
        if options && arg.starts_with("-p") && arg.len() > 2 && !arg.starts_with("-p=") {
            args.extend(["-p".to_string(), arg[2..].to_string()]);
        } else {
            args.push(arg.clone());
        }
    }
    let profiles = take_flag_values(&mut args, &["-p", "--profile"]);
    if profiles.len() > 1 {
        bail!("Genie accepts one -p settings layer");
    }
    if args
        .iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| a == "-p" || a == "--profile")
    {
        bail!("Genie -p requires a plain profile name");
    }
    let profile = profiles.last().map(String::as_str);
    if profile.is_some_and(|p| {
        p.is_empty()
            || !p
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }) {
        bail!("Genie -p requires a plain profile name");
    }
    let mut layer = toml::Table::new();
    // The layer replaces these base values, so it has to carry them. Genie runs the base
    // config's hooks as well as the layer's, so copying those would run them twice.
    let mut base = read_table(&root.join("config.toml"))?;
    if let Some(value) = base.remove("developer_instructions") {
        layer.insert("developer_instructions".into(), value);
    }
    if let Some(profile) = profile {
        let path = root.join(format!("{profile}.config.toml"));
        if !path.exists() {
            bail!("Genie profile {} does not exist", path.display());
        }
        merge(&mut layer, read_table(&path)?, false)?;
    }
    add_hcom_writable_root(&mut layer, &base, &root)?;
    let expected = super::codex::hook_json_for("genie");
    let mut expected: toml::Table = toml::from_str(&toml::to_string(&expected)?)?;
    // Interrupt was added after Genie's measured hook surface.
    expected
        .get_mut("hooks")
        .and_then(toml::Value::as_table_mut)
        .unwrap()
        .remove("Interrupt");
    if layer.get("hooks").is_some_and(|v| !v.is_table()) {
        bail!("Genie hooks must be a table");
    }
    if let Some(hooks) = layer.get("hooks").and_then(toml::Value::as_table) {
        for event in [
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "Stop",
        ] {
            if hooks.get(event).is_some_and(|v| !v.is_array()) {
                bail!("Genie hooks.{event} must be an array");
            }
        }
    }
    merge(&mut layer, expected, false)?;
    if !bootstrap.is_empty() || system_prompt.is_some() {
        if layer
            .get("developer_instructions")
            .is_some_and(|v| !v.is_str())
        {
            bail!("Genie developer_instructions must be a string");
        }
        let existing = layer
            .get("developer_instructions")
            .and_then(toml::Value::as_str)
            .unwrap_or("");
        layer.insert(
            "developer_instructions".into(),
            toml::Value::String(
                [bootstrap, existing, system_prompt.unwrap_or("")]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n"),
            ),
        );
    }
    let text = format!("{HEADER}{}", toml::to_string(&layer)?);
    // Per-content names avoid one concurrent launch replacing another's identity.
    let digest = super::runtime::content_digest(&[("config.toml", text.as_bytes())]);
    let name = format!("hcom-{digest}");
    let path = root.join(format!("{name}.config.toml"));
    match std::fs::read_to_string(&path) {
        Ok(old) if old == text => {}
        Ok(old) if !old.starts_with(HEADER) => {
            bail!("Refusing to replace unowned Genie layer {}", path.display())
        }
        Ok(_) => crate::paths::atomic_write_io(&path, &text)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::paths::atomic_write_io(&path, &text)?
        }
        Err(e) => return Err(e.into()),
    }
    remove_old_launch_layers(&root, &path);
    insert_before_separator(&mut args, ["-p".into(), name]);
    if !args
        .iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| a == "--dangerously-bypass-hook-trust")
    {
        insert_before_separator(&mut args, ["--dangerously-bypass-hook-trust".into()]);
    }
    Ok(args)
}

/// Let sandboxed commands reach hcom's state, as `ensure_hcom_writable` does for Codex.
fn add_hcom_writable_root(layer: &mut toml::Table, base: &toml::Table, root: &Path) -> Result<()> {
    use crate::tools::codex_preprocessing::table_writable_roots;
    let mut roots = table_writable_roots(layer, root)
        .or_else(|| table_writable_roots(base, root))
        .unwrap_or_default();
    let hcom_dir = crate::paths::hcom_dir().to_string_lossy().into_owned();
    if !roots.contains(&hcom_dir) {
        roots.push(hcom_dir);
    }
    layer
        .entry("sandbox_workspace_write")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .context("Genie sandbox_workspace_write must be a table")?
        .insert(
            "writable_roots".into(),
            toml::Value::Array(roots.into_iter().map(toml::Value::String).collect()),
        );
    Ok(())
}

/// Each launch has its own bootstrap, so its own layer. Genie reads it at startup.
fn remove_old_launch_layers(root: &Path, keep: &Path) {
    const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 60 * 60);
    for path in owned_layers(root).unwrap_or_default() {
        let old = path
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > MAX_AGE));
        if old && path != keep {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn owned_layers(root: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with("hcom")
            && name.ends_with(".config.toml")
            && super::runtime::file_is_hcom_owned(&path, |s| s.starts_with(HEADER))?
        {
            paths.push(path);
        }
    }
    Ok(paths)
}

pub fn remove() -> Result<bool> {
    remove_at(&home())
}

fn remove_at(root: &Path) -> Result<bool> {
    let paths = owned_layers(root)?;
    for path in &paths {
        std::fs::remove_file(path)?;
    }
    Ok(!paths.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::test_helpers::{EnvVarGuard, isolated_test_env};
    use crate::tool::Tool;
    use serial_test::serial;

    #[test]
    #[serial]
    fn genie_layer_preserves_profile_hooks_and_resume_fork() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let tmp = tempfile::tempdir().unwrap();
        let base = "developer_instructions = 'User instructions'\n[sandbox_workspace_write]\nwritable_roots = ['shared']\n[hooks]\nStop = [{hooks = [{type = 'command', command = 'base-hook'}]}]\n";
        std::fs::write(tmp.path().join("config.toml"), base).unwrap();
        std::fs::write(tmp.path().join("work.config.toml"), "model = 'user-model'\n[hooks]\nStop = [{hooks = [{type = 'command', command = 'user-hook'}]}]\n").unwrap();
        for command in ["resume", "fork"] {
            let ctx = LaunchCtx {
                tool: Tool::Genie,
                env: [(
                    "GENIE_HOME".into(),
                    tmp.path().to_string_lossy().into_owned(),
                )]
                .into(),
                cwd: tmp.path().to_path_buf(),
                args: [command, "thread-id", "-p", "work"]
                    .map(str::to_owned)
                    .to_vec(),
                auto_approve: false,
            };
            let args = launch_args(&ctx, "BOOTSTRAP", None).unwrap();
            assert_eq!(&args[..2], &[command, "thread-id"]);
            assert!(!args.iter().any(|a| a == "-c"));
            let mut compact = ctx.clone();
            compact.args = [command, "thread-id", "-pwork"].map(str::to_owned).to_vec();
            assert_eq!(launch_args(&compact, "BOOTSTRAP", None).unwrap(), args);
            let profile = &args[args.iter().position(|a| a == "-p").unwrap() + 1];
            let path = tmp.path().join(format!("{profile}.config.toml"));
            let text = std::fs::read_to_string(&path).unwrap();
            let table: toml::Table = toml::from_str(&text).unwrap();
            assert_eq!(table["hooks"]["Stop"].as_array().unwrap().len(), 2);
            assert!(text.contains("user-hook") && text.contains("genie-stop"));
            // Genie runs the base config's own hooks itself.
            assert!(!text.contains("base-hook"));
            let roots = table["sandbox_workspace_write"]["writable_roots"]
                .as_array()
                .unwrap();
            assert_eq!(
                roots[0].as_str(),
                Some(&*tmp.path().join("shared").to_string_lossy())
            );
            assert_eq!(
                roots[1].as_str(),
                Some(&*crate::paths::hcom_dir().to_string_lossy())
            );
            assert_eq!(table["model"].as_str(), Some("user-model"));
            assert_eq!(
                table["developer_instructions"].as_str(),
                Some("BOOTSTRAP\n\nUser instructions")
            );
            let modified = path.metadata().unwrap().modified().unwrap();
            assert_eq!(launch_args(&ctx, "BOOTSTRAP", None).unwrap(), args);
            assert_eq!(path.metadata().unwrap().modified().unwrap(), modified);
        }
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("config.toml")).unwrap(),
            base
        );
        assert_eq!(owned_layers(tmp.path()).unwrap().len(), 1);
    }

    #[test]
    #[serial]
    fn genie_rejects_unsafe_profile_names_and_config_overrides() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let tmp = tempfile::tempdir().unwrap();
        for args in [
            vec!["-p", "../escape"],
            vec!["-p", "C:\\escape"],
            vec!["-p", "/escape"],
            vec!["-p../escape"],
            vec!["-p"],
            vec!["-c", "x=1"],
        ] {
            let ctx = LaunchCtx {
                tool: Tool::Genie,
                env: [(
                    "GENIE_HOME".into(),
                    tmp.path().to_string_lossy().into_owned(),
                )]
                .into(),
                cwd: tmp.path().into(),
                args: args.into_iter().map(str::to_owned).collect(),
                auto_approve: false,
            };
            assert!(launch_args(&ctx, "", None).is_err());
        }
    }

    #[test]
    #[serial]
    fn genie_default_home_and_remove_preserve_user_files() {
        let (_dir, _hcom_dir, _home, _guard) = isolated_test_env();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(".genie");
        let ctx = LaunchCtx {
            tool: Tool::Genie,
            env: [("HOME".into(), tmp.path().to_string_lossy().into_owned())].into(),
            cwd: tmp.path().into(),
            args: Vec::new(),
            auto_approve: false,
        };
        let args = launch_args(&ctx, "", None).unwrap();
        assert_eq!(args[0], "-p");
        assert!(args[1].starts_with("hcom-"));
        let path = root.join(format!("{}.config.toml", args[1]));
        let table = read_table(&path).unwrap();
        for event in [
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "Stop",
        ] {
            assert!(
                table["hooks"][event][0]["hooks"][0]["command"]
                    .as_str()
                    .unwrap()
                    .contains("genie-")
            );
        }
        assert!(table["hooks"].get("Interrupt").is_none());
        std::fs::write(root.join("config.toml"), "model = 'user-model'\n").unwrap();
        std::fs::write(root.join("hcom-user.config.toml"), "# user file\n").unwrap();
        assert!(remove_at(&root).unwrap());
        assert!(!path.exists());
        assert!(root.join("config.toml").exists());
        assert!(root.join("hcom-user.config.toml").exists());
        assert!(!remove_at(&root).unwrap());
        std::fs::write(&path, "# user file\n").unwrap();
        assert!(launch_args(&ctx, "", None).is_err());
    }

    #[test]
    fn genie_removes_only_old_launch_layers_it_owns() {
        let tmp = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str, days: u64| {
            let path = tmp.path().join(name);
            std::fs::write(&path, text).unwrap();
            let age = std::time::Duration::from_secs(days * 24 * 60 * 60);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - age)
                .unwrap();
            path
        };
        let old = write("hcom-old.config.toml", HEADER, 31);
        let kept = [
            write("hcom-new.config.toml", HEADER, 29),
            write("hcom-current.config.toml", HEADER, 31),
            write("hcom-user.config.toml", "# user file\n", 31),
        ];
        remove_old_launch_layers(tmp.path(), &kept[1]);
        assert!(!old.exists());
        assert!(kept.iter().all(|path| path.exists()));
    }

    #[test]
    #[serial]
    fn genie_custom_home_owns_its_hooks_and_transcripts() {
        let (_dir, _hcom_dir, home, _guard) = isolated_test_env();
        let custom = home.join("custom-genie");
        let _env = EnvVarGuard::set("GENIE_HOME", &custom);
        let rollout = custom.join("sessions/2026/12/28/rollout-time-id.jsonl");
        assert_eq!(
            crate::transcript::detect_tool_from_path(&rollout.to_string_lossy()),
            Some(Tool::Genie)
        );
        let codex = home.join("other/sessions/rollout-time-id.jsonl");
        assert_eq!(
            crate::transcript::detect_tool_from_path(&codex.to_string_lossy()),
            Some(Tool::Codex)
        );
        let bracketed = home.join("genie[work]");
        let file = bracketed.join("sessions/2026/rollout-time-thread-id.jsonl");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        let found = crate::hooks::codex::derive_transcript_path_at("thread-id", &bracketed);
        assert_eq!(found.map(PathBuf::from), Some(file));
        #[cfg(windows)]
        {
            let verbatim = bracketed.canonicalize().unwrap();
            assert!(verbatim.to_string_lossy().starts_with(r"\\?\"));
            assert!(
                crate::hooks::codex::derive_transcript_path_at("thread-id", &verbatim).is_some()
            );
        }
        // The hook's own process env wins over hcom's configured default.
        std::fs::write(
            crate::paths::hcom_path(&["env"]),
            "GENIE_HOME=/configured\n",
        )
        .unwrap();
        let mut ctx = crate::shared::context::HcomContext::from_os();
        ctx.raw_env
            .insert("GENIE_HOME".into(), custom.to_string_lossy().into_owned());
        assert_eq!(home_for_hook(&ctx), custom);
    }

    #[test]
    fn genie_measured_payload_uses_codex_fields() {
        let payload = crate::hooks::HookPayload::from_codex_native(
            "PostToolUse",
            serde_json::json!({
                "session_id": "thread-id", "hook_event_name": "PostToolUse",
                "cwd": "/workspace", "tool_name": "Bash",
                "tool_input": {"command": "echo test"}, "tool_response": "test"
            }),
        );
        assert_eq!(payload.session_id.as_deref(), Some("thread-id"));
        assert_eq!(payload.tool_name, "Bash");
        assert_eq!(payload.tool_input["command"], "echo test");
        assert_eq!(payload.tool_result, "test");
        assert_eq!(payload.hook_name, "PostToolUse");
        assert!(matches!(
            Tool::Genie.spec().resume.unwrap().resume,
            crate::integration_spec::ResumeArgs::Subcommand("resume")
        ));
        assert!(matches!(
            Tool::Genie.spec().resume.unwrap().fork,
            Some(crate::integration_spec::ForkArgs::Subcommand("fork"))
        ));
    }
}
