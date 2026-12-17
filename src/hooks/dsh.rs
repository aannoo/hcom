//! DeepSeek Harness loads a Cordis overlay for one Web or TUI process.
use super::pi_family::PiFamily;
use super::runtime::{self, LaunchCtx, PerRunAdapter, RuntimeInjection};
use crate::tool::Tool;
use anyhow::Result;

pub(crate) const RPC: PiFamily = PiFamily {
    tool: Tool::Dsh,
    recover_soft_stopped: false,
};

pub static PER_RUN: PerRunAdapter = PerRunAdapter {
    prepare,
    cleanup_legacy: |_| Ok(()),
    ensure_permissions: None,
    managed_value_flags: &["--patch"],
    strip_legacy_args: None,
};

pub fn validate(args: &[String]) -> Vec<String> {
    if args
        .first()
        .is_some_and(|s| !s.starts_with('-') && !matches!(s.as_str(), "web" | "tui"))
        || args
            .iter()
            .any(|s| s == "--profile" || s.starts_with("--profile="))
    {
        return vec!["Use hcom dsh web or hcom dsh tui.".into()];
    }
    if args
        .iter()
        .any(|s| s == "--resume" || s.starts_with("--resume="))
    {
        return vec!["DSH delivery requires a fresh chat. Omit --resume.".into()];
    }
    Vec::new()
}

fn prepare(ctx: &LaunchCtx) -> Result<RuntimeInjection> {
    let plugin =
        runtime::publish_file("dsh", "hcom.mjs", include_bytes!("../dsh_plugin/hcom.mjs"))?;
    // DSH resolves relative paths from the profile, not the overlay location.
    let patch =
        serde_json::json!([{ "insert": [{ "id": "hcom", "name": plugin.canonicalize()? }] }]);
    let path = runtime::publish_file("dsh", "hcom.yml", &serde_json::to_vec(&patch)?)?;
    let mut args = ctx.args.clone();
    if !matches!(args.first().map(String::as_str), Some("web" | "tui")) {
        args.insert(0, "web".to_string());
    }
    // The DSH launcher stops parsing overlays at the first app flag.
    let mut at = 1;
    while let Some(arg) = args.get(at) {
        if arg == "--patch" {
            anyhow::ensure!(at + 1 < args.len(), "missing path after --patch");
            at += 2;
        } else if arg.starts_with("--patch=") {
            at += 1;
        } else {
            break;
        }
    }
    args.splice(
        at..at,
        ["--patch".into(), path.to_string_lossy().into_owned()],
    );
    Ok(RuntimeInjection { args, env: vec![] })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn overlay_precedes_web_options_and_preserves_user_patches() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::hooks::test_helpers::EnvVarGuard::set("HCOM_DIR", dir.path());
        let mut ctx = LaunchCtx::ambient(Tool::Dsh, false);
        ctx.args = ["web", "--patch", "user.yml", "--no-open", "--port", "0"]
            .map(String::from)
            .to_vec();
        let plan = prepare(&ctx).unwrap();
        assert_eq!(&plan.args[..4], ["web", "--patch", "user.yml", "--patch"]);
        assert_eq!(&plan.args[5..], ["--no-open", "--port", "0"]);
        let data = std::fs::read(&plan.args[4]).unwrap();
        let patch: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert!(std::path::Path::new(patch[0]["insert"][0]["name"].as_str().unwrap()).is_file());
    }

    #[test]
    fn only_new_web_and_tui_chats_can_join() {
        for profile in [
            "headless",
            "sdk",
            "acp",
            "plugin",
            "--profile",
            "--profile=sdk",
        ] {
            assert!(!validate(&[profile.into()]).is_empty());
        }
        assert!(validate(&[]).is_empty());
        assert!(validate(&["web".into(), "--no-open".into()]).is_empty());
        assert!(validate(&["tui".into(), "--agent-preset".into(), "chat".into()]).is_empty());
        assert!(!validate(&["tui".into(), "--resume".into()]).is_empty());
        assert!(!validate(&["tui".into(), "--resume=old".into()]).is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn tui_keeps_profile_and_app_flags_after_the_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let _guard = crate::hooks::test_helpers::EnvVarGuard::set("HCOM_DIR", dir.path());
        let mut ctx = LaunchCtx::ambient(Tool::Dsh, false);
        ctx.args = ["tui", "--patch=user.yml", "--agent-preset", "chat"]
            .map(String::from)
            .to_vec();
        let args = prepare(&ctx).unwrap().args;
        assert_eq!(&args[..3], ["tui", "--patch=user.yml", "--patch"]);
        assert_eq!(&args[4..], ["--agent-preset", "chat"]);
    }
}
