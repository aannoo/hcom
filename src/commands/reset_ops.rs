use std::fs;

use crate::paths::{ARCHIVE_DIR, FLAGS_DIR, LAUNCH_DIR, LOGS_DIR, hcom_dir};
use crate::shared::shorten_path;

/// Clean temp files (launch scripts, prompts, old logs).
pub(crate) fn clean_temp_files() {
    let base = hcom_dir();
    let cutoff_24h = crate::shared::time::now_epoch_f64() - 86400.0;
    let cutoff_30d = crate::shared::time::now_epoch_f64() - 30.0 * 86400.0;

    let launch_dir = base.join(LAUNCH_DIR);
    if launch_dir.exists()
        && let Ok(rd) = fs::read_dir(&launch_dir)
    {
        for entry in rd.filter_map(|e| e.ok()) {
            if entry.path().is_file()
                && let Ok(meta) = entry.metadata()
                && let Ok(mtime) = meta.modified()
            {
                let secs = crate::shared::system_time_to_epoch_f64(mtime);
                if secs < cutoff_24h {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    let prompts_dir = base.join(".tmp").join("prompts");
    if prompts_dir.exists()
        && let Ok(rd) = fs::read_dir(&prompts_dir)
    {
        for entry in rd.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("md")
                && let Ok(meta) = entry.metadata()
                && let Ok(mtime) = meta.modified()
            {
                let secs = crate::shared::system_time_to_epoch_f64(mtime);
                if secs < cutoff_24h {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }

    let logs_dir = base.join(LOGS_DIR);
    if logs_dir.exists()
        && let Ok(rd) = fs::read_dir(&logs_dir)
    {
        for entry in rd.filter_map(|e| e.ok()) {
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with("background_")
                && name.ends_with(".log")
                && let Ok(meta) = entry.metadata()
                && let Ok(mtime) = meta.modified()
            {
                let secs = crate::shared::system_time_to_epoch_f64(mtime);
                if secs < cutoff_30d {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
}

/// Archive and reset config files. The next config load writes fresh defaults.
pub(crate) fn reset_config() -> i32 {
    let base = hcom_dir();
    let archive_dir = base.join(ARCHIVE_DIR).join("config");
    let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S").to_string();
    let mut found = false;
    let mut exit_code = 0;

    for name in ["config.toml", "config.env", "env"] {
        let path = base.join(name);
        if !path.exists() {
            continue;
        }
        found = true;
        let archived = archive_dir.join(format!("{name}.{timestamp}"));
        // Copy, then remove: a symlinked config is archived by content and only
        // the link goes away, leaving the file it points to alone.
        let result = fs::create_dir_all(&archive_dir)
            .and_then(|()| fs::copy(&path, &archived))
            .and_then(|_| fs::remove_file(&path));
        match result {
            Ok(()) => println!(
                "Archived {name} to {}",
                shorten_path(&archived.to_string_lossy())
            ),
            Err(err) => {
                eprintln!("Error: Failed to archive {name}: {err}");
                exit_code = 1;
            }
        }
    }

    if !found {
        println!("No config file to reset");
    }
    exit_code
}

pub(crate) fn clear_full_reset_artifacts() {
    let pidtrack = hcom_dir().join(".tmp").join("launched_pids.json");
    let _ = fs::remove_file(pidtrack);

    let device_id_file = hcom_dir().join(".tmp").join("device_id");
    let _ = fs::remove_file(&device_id_file);

    let instance_count_file = hcom_dir().join(FLAGS_DIR).join("instance_count");
    let _ = fs::remove_file(&instance_count_file);

    // Every instance was stopped first, so no running agent loads these.
    let _ = fs::remove_dir_all(crate::hooks::runtime::integrations_dir());
}

pub(crate) fn print_archive_result(result: anyhow::Result<Option<std::path::PathBuf>>) -> i32 {
    match result {
        Ok(Some(path)) => {
            println!("Archived to {}/", shorten_path(&path.to_string_lossy()));
            println!("Started fresh HCOM conversation");
            0
        }
        Ok(None) => {
            println!("No HCOM conversation to clear");
            0
        }
        Err(e) => {
            eprintln!("Error: Failed to reset the database: {e:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archived_config(base: &std::path::Path, name: &str) -> String {
        let entry = fs::read_dir(base.join(ARCHIVE_DIR).join("config"))
            .unwrap()
            .map(|entry| entry.unwrap())
            .find(|entry| {
                let file = entry.file_name();
                file.to_string_lossy().starts_with(&format!("{name}."))
            });
        fs::read_to_string(entry.unwrap().path()).unwrap()
    }

    #[test]
    #[serial_test::serial]
    fn config_reset_archives_every_config_file() {
        let (_tmp, base, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let files = [
            ("config.toml", "[tui]\ntheme = 'light'\n"),
            ("env", "ANTHROPIC_MODEL=old\n"),
            ("config.env", "HCOM_TAG=legacy\n"),
        ];
        for (name, contents) in files {
            fs::write(base.join(name), contents).unwrap();
        }
        assert_eq!(reset_config(), 0);
        for (name, contents) in files {
            assert!(!base.join(name).exists());
            assert_eq!(archived_config(&base, name), contents);
        }
        // The next load starts from defaults, not the old values.
        assert_eq!(crate::config::HcomConfig::load(None).theme, "");
        let env = crate::config::load_env_extras(&base.join("env"));
        assert_eq!(env["ANTHROPIC_MODEL"], "");
    }

    #[test]
    #[serial_test::serial]
    fn config_reset_keeps_files_when_archiving_fails() {
        let (_tmp, base, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        fs::create_dir_all(base.join(ARCHIVE_DIR)).unwrap();
        fs::write(base.join(ARCHIVE_DIR).join("config"), "occupied").unwrap();
        fs::write(base.join("config.toml"), "# config").unwrap();

        assert_eq!(reset_config(), 1);
        assert_eq!(
            fs::read_to_string(base.join("config.toml")).unwrap(),
            "# config"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn config_reset_unlinks_a_symlinked_config_and_keeps_its_target() {
        let (_tmp, base, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let target = base.join("dotfiles.toml");
        fs::write(&target, "[tui]\ntheme = 'light'\n").unwrap();
        std::os::unix::fs::symlink(&target, base.join("config.toml")).unwrap();

        assert_eq!(reset_config(), 0);
        assert!(!base.join("config.toml").is_symlink());
        let original = fs::read_to_string(&target).unwrap();
        assert_eq!(archived_config(&base, "config.toml"), original);
        assert_eq!(original, "[tui]\ntheme = 'light'\n");
    }

    #[test]
    #[serial_test::serial]
    fn full_reset_deletes_per_run_artifacts() {
        let (_tmp, _hcom_dir, _home, _guard) = crate::hooks::test_helpers::isolated_test_env();
        let artifact = crate::hooks::runtime::publish_file("pi", "hcom.ts", b"x").unwrap();
        clear_full_reset_artifacts();
        assert!(!artifact.exists());
        assert!(!crate::hooks::runtime::integrations_dir().exists());
    }
}
