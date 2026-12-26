//! Tool family detection, hook→tool mapping, and per-tool helpers.
//!
//! and tool-specific settings module patterns.

use crate::tool::Tool;

/// Extract human-readable detail from tool input for status display.
///
/// Reads per-tool tool-name categories from `IntegrationSpec.status_detail`.
/// Returns the relevant field (command for bash, file_path for file ops,
/// prompt for delegate) or empty string if tool not recognized.
pub fn extract_tool_detail(tool: &str, tool_name: &str, tool_input: &serde_json::Value) -> String {
    let Ok(tool_enum) = tool.parse::<Tool>() else {
        return String::new();
    };
    let detail = &tool_enum.spec().status_detail;

    if detail.bash.contains(&tool_name) {
        return tool_input
            .get("command")
            .or_else(|| tool_input.get("CommandLine"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
    }
    let is_notebook_edit = tool_enum == Tool::Claude && tool_name == "NotebookEdit";
    if detail.file.contains(&tool_name) || is_notebook_edit {
        return tool_input
            .get("file_path")
            .or_else(|| tool_input.get("filePath")) // opencode/kilo
            .or_else(|| tool_input.get("notebook_path")) // claude NotebookEdit
            .or_else(|| tool_input.get("Path")) // antigravity
            .or_else(|| tool_input.get("TargetFile")) // antigravity
            .or_else(|| tool_input.get("path")) // cursor/copilot
            .and_then(|v| v.as_str())
            .or_else(|| patch_first_file(tool_input)) // apply_patch envelopes
            .unwrap_or("")
            .to_string();
    }
    if detail.delegate.contains(&tool_name) {
        return tool_input
            .get("prompt")
            .or_else(|| tool_input.get("task"))
            .or_else(|| tool_input.get("message")) // codex spawn_agent
            .or_else(|| tool_input.get("description")) // kimi AgentSwarm
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
    }

    String::new()
}

/// Files an `apply_patch` envelope writes, in order. Codex passes the patch as
/// `{"command": patch}`, OpenCode/Kilo as `{"patchText": patch}`, Copilot as the
/// bare patch.
pub fn patch_files(tool_input: &serde_json::Value) -> Vec<&str> {
    let Some(patch) = tool_input
        .get("command")
        .or_else(|| tool_input.get("patchText"))
        .unwrap_or(tool_input)
        .as_str()
    else {
        return Vec::new();
    };
    patch
        .lines()
        .filter_map(|line| {
            [
                "*** Update File: ",
                "*** Add File: ",
                "*** Delete File: ",
                "*** Move to: ",
            ]
            .iter()
            .find_map(|prefix| line.strip_prefix(prefix))
        })
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .collect()
}

fn patch_first_file(tool_input: &serde_json::Value) -> Option<&str> {
    patch_files(tool_input).into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec_for(tool: &str) -> &'static crate::integration_spec::StatusDetailSpec {
        &tool.parse::<Tool>().unwrap().spec().status_detail
    }

    #[test]
    fn test_tool_name_mappings_claude() {
        let d = spec_for("claude");
        assert!(d.bash.contains(&"Bash"));
        assert!(d.file.contains(&"Write"));
        assert!(d.file.contains(&"Edit"));
        assert!(d.delegate.contains(&"Task"));
    }

    #[test]
    fn test_tool_name_mappings_gemini() {
        let d = spec_for("gemini");
        assert!(d.bash.contains(&"run_shell_command"));
        assert!(d.file.contains(&"write_file"));
        assert!(d.delegate.contains(&"invoke_agent"));
    }

    #[test]
    fn test_tool_name_mappings_codex() {
        let d = spec_for("codex");
        assert!(d.bash.contains(&"Bash"));
        assert!(d.file.contains(&"apply_patch"));
        assert!(d.delegate.contains(&"spawn_agent"));
    }

    #[test]
    fn test_extract_tool_detail_codex_patch_and_spawn() {
        let patch = serde_json::json!({
            "command": "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-x\n+y\n*** Add File: b.rs\n*** End Patch"
        });
        assert_eq!(
            extract_tool_detail("codex", "apply_patch", &patch),
            "src/a.rs"
        );
        assert_eq!(patch_files(&patch), ["src/a.rs", "b.rs"]);
        let spawn = serde_json::json!({"message": "review the diff"});
        assert_eq!(
            extract_tool_detail("codex", "spawn_agent", &spawn),
            "review the diff"
        );
    }

    #[test]
    fn test_extract_tool_detail_opencode_family() {
        for tool in ["opencode", "kilo"] {
            let bash = serde_json::json!({"command": "cargo test", "description": "run tests"});
            assert_eq!(extract_tool_detail(tool, "bash", &bash), "cargo test");
            let edit = serde_json::json!({"filePath": "/src/main.rs", "oldString": "a"});
            assert_eq!(extract_tool_detail(tool, "edit", &edit), "/src/main.rs");
            let write = serde_json::json!({"filePath": "/src/lib.rs", "content": "x"});
            assert_eq!(extract_tool_detail(tool, "write", &write), "/src/lib.rs");
            let patch = serde_json::json!({
                "patchText": "*** Begin Patch\n*** Add File: new.rs\n+x\n*** End Patch"
            });
            assert_eq!(extract_tool_detail(tool, "apply_patch", &patch), "new.rs");
            let task = serde_json::json!({"description": "review", "prompt": "review the diff"});
            assert_eq!(extract_tool_detail(tool, "task", &task), "review the diff");

            // OpenCode 2 tool names and inputs.
            assert_eq!(extract_tool_detail(tool, "shell", &bash), "cargo test");
            let edit2 = serde_json::json!({"path": "/src/main.rs", "oldString": "a"});
            assert_eq!(extract_tool_detail(tool, "edit", &edit2), "/src/main.rs");
            assert_eq!(extract_tool_detail(tool, "patch", &patch), "new.rs");
            let subagent = serde_json::json!({"agent": "general", "prompt": "review the diff"});
            assert_eq!(
                extract_tool_detail(tool, "subagent", &subagent),
                "review the diff"
            );
        }
    }

    #[test]
    fn test_extract_tool_detail_kimi_swarm_uses_description() {
        let swarm = serde_json::json!({"description": "audit modules", "items": ["a", "b"]});
        assert_eq!(
            extract_tool_detail("kimi", "AgentSwarm", &swarm),
            "audit modules"
        );
    }

    #[test]
    fn test_tool_name_mappings_antigravity() {
        let d = spec_for("antigravity");
        assert!(d.bash.contains(&"run_command"));
        assert!(d.file.contains(&"write_to_file"));
        assert!(d.file.contains(&"replace_file_content"));
        assert!(d.file.contains(&"multi_replace_file_content"));
        assert!(d.delegate.contains(&"invoke_subagent"));
    }

    #[test]
    fn test_extract_tool_detail_bash() {
        let input = serde_json::json!({"command": "ls -la"});
        assert_eq!(extract_tool_detail("claude", "Bash", &input), "ls -la");
        assert_eq!(
            extract_tool_detail("gemini", "run_shell_command", &input),
            "ls -la"
        );
        assert_eq!(extract_tool_detail("codex", "Bash", &input), "ls -la");
    }

    #[test]
    fn test_extract_tool_detail_antigravity_bash() {
        let input = serde_json::json!({"CommandLine": "ls -la"});
        assert_eq!(
            extract_tool_detail("antigravity", "run_command", &input),
            "ls -la"
        );
    }

    #[test]
    fn test_extract_tool_detail_antigravity_path() {
        let write = serde_json::json!({"Path": "/work/a.txt", "Content": "ok"});
        for tool_name in ["write_file", "edit_file"] {
            let detail = extract_tool_detail("antigravity", tool_name, &write);
            assert_eq!(detail, "/work/a.txt", "{tool_name}");
        }
    }

    #[test]
    fn test_extract_tool_detail_antigravity_file() {
        let input = serde_json::json!({"TargetFile": "/src/main.rs"});
        assert_eq!(
            extract_tool_detail("antigravity", "write_to_file", &input),
            "/src/main.rs"
        );
    }

    #[test]
    fn test_extract_tool_detail_file() {
        let input = serde_json::json!({"file_path": "/src/main.rs"});
        assert_eq!(
            extract_tool_detail("claude", "Write", &input),
            "/src/main.rs"
        );
        assert_eq!(
            extract_tool_detail("gemini", "write_file", &input),
            "/src/main.rs"
        );
    }

    #[test]
    fn test_extract_tool_detail_notebook_edit() {
        let input = serde_json::json!({"notebook_path": "/src/analysis.ipynb"});
        assert_eq!(
            extract_tool_detail("claude", "NotebookEdit", &input),
            "/src/analysis.ipynb"
        );
    }

    #[test]
    fn test_extract_tool_detail_covers_all_registered_operations() {
        let input = serde_json::json!({
            "command": "echo ok",
            "CommandLine": "echo ok",
            "file_path": "/src/main.rs",
            "TargetFile": "/src/main.rs",
            "path": "/src/main.rs",
            "prompt": "delegate",
            "task": "delegate",
        });

        for spec in crate::integration_spec::ALL {
            for operation in spec.status_detail.bash {
                assert!(
                    !extract_tool_detail(spec.name, operation, &input).is_empty(),
                    "shell detail extraction missing for {} tool:{}",
                    spec.name,
                    operation
                );
            }
            for operation in spec.status_detail.file {
                assert!(
                    !extract_tool_detail(spec.name, operation, &input).is_empty(),
                    "file detail extraction missing for {} tool:{}",
                    spec.name,
                    operation
                );
            }
            for operation in spec.status_detail.delegate {
                assert!(
                    !extract_tool_detail(spec.name, operation, &input).is_empty(),
                    "delegate detail extraction missing for {} tool:{}",
                    spec.name,
                    operation
                );
            }
        }
    }

    #[test]
    fn test_extract_tool_detail_delegate() {
        let input = serde_json::json!({"prompt": "analyze this code"});
        assert_eq!(
            extract_tool_detail("claude", "Task", &input),
            "analyze this code"
        );

        // Fallback to "task" field
        let input2 = serde_json::json!({"task": "do something"});
        assert_eq!(extract_tool_detail("omp", "task", &input2), "do something");
    }

    #[test]
    fn test_extract_tool_detail_cursor() {
        // Shell command (and the run_terminal_cmd variant) → command field.
        let shell = serde_json::json!({"command": "cargo build", "description": "build"});
        assert_eq!(
            extract_tool_detail("cursor", "Shell", &shell),
            "cargo build"
        );
        assert_eq!(
            extract_tool_detail("cursor", "run_terminal_cmd", &shell),
            "cargo build"
        );
        // Edit (StrReplace) and Write → `path` field (cursor uses `path`, not file_path).
        let edit =
            serde_json::json!({"path": "/src/main.rs", "old_string": "a", "new_string": "b"});
        assert_eq!(
            extract_tool_detail("cursor", "StrReplace", &edit),
            "/src/main.rs"
        );
        let write = serde_json::json!({"path": "/src/lib.rs", "contents": "x"});
        assert_eq!(
            extract_tool_detail("cursor", "Write", &write),
            "/src/lib.rs"
        );
        // Delegate (Task/Subagent) → prompt field.
        let task = serde_json::json!({"prompt": "explore the codebase", "subagent_type": "x"});
        assert_eq!(
            extract_tool_detail("cursor", "Task", &task),
            "explore the codebase"
        );
        assert_eq!(
            extract_tool_detail("cursor", "Subagent", &task),
            "explore the codebase"
        );
        // `Edit` is a Claude tool name, never emitted by cursor → no detail.
        assert_eq!(extract_tool_detail("cursor", "Edit", &edit), "");
    }

    /// PascalCase hook events, which hcom registers, report Claude's tool names.
    #[test]
    fn test_extract_tool_detail_copilot() {
        let detail = |name: &str, input| extract_tool_detail("copilot", name, &input);
        let shell = serde_json::json!({"command": "cargo build"});
        assert_eq!(detail("Bash", shell.clone()), "cargo build");
        let file = serde_json::json!({"path": "/src/main.rs"});
        assert_eq!(detail("Edit", file.clone()), "/src/main.rs");
        assert_eq!(detail("Write", file), "/src/main.rs");
        // apply_patch's input is the bare patch text.
        let patch = "*** Begin Patch\n*** Add File: a.txt\n+ok\n*** End Patch\n";
        assert_eq!(detail("Edit", serde_json::json!(patch)), "a.txt");
        let task = serde_json::json!({"prompt": "explore the codebase"});
        assert_eq!(detail("Agent", task), "explore the codebase");
        assert_eq!(detail("bash", shell), "");
    }

    #[test]
    fn test_extract_tool_detail_qoder() {
        // Qoder uses Claude-style tool names and input keys.
        let shell = serde_json::json!({"command": "cargo build", "description": "build"});
        assert_eq!(extract_tool_detail("qoder", "Bash", &shell), "cargo build");
        let write = serde_json::json!({"file_path": "/src/lib.rs", "content": "x"});
        assert_eq!(extract_tool_detail("qoder", "Write", &write), "/src/lib.rs");
        assert_eq!(extract_tool_detail("qoder", "Edit", &write), "/src/lib.rs");
        let agent = serde_json::json!({"prompt": "explore the codebase"});
        assert_eq!(
            extract_tool_detail("qoder", "Agent", &agent),
            "explore the codebase"
        );
        assert_eq!(extract_tool_detail("qoder", "Read", &write), "");
    }

    #[test]
    fn test_extract_tool_detail_unknown() {
        let input = serde_json::json!({"command": "ls"});
        assert_eq!(extract_tool_detail("claude", "UnknownTool", &input), "");
        assert_eq!(extract_tool_detail("unknown_tool", "Bash", &input), "");
    }

    #[test]
    fn test_extract_tool_detail_missing_field() {
        let input = serde_json::json!({});
        assert_eq!(extract_tool_detail("claude", "Bash", &input), "");
    }
}
