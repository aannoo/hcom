//! Antigravity transcript parser (`brain/<id>/.system_generated/logs/*.jsonl`).
//!
//! One JSON object per step. The ones that matter here:
//!
//! ```jsonc
//! {"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"…",
//!  "content":"<USER_REQUEST>\n…\n</USER_REQUEST>\n<ADDITIONAL_METADATA>…"}
//! {"source":"MODEL","type":"PLANNER_RESPONSE","content":"…","model":"…",
//!  "input_tokens":1,"cache_read_tokens":2,"output_tokens":3,
//!  "tool_calls":[{"name":"run_command","args":{"CommandLine":"…"}}]}
//! {"source":"MODEL","type":"GENERIC","exit_code":0,"content":"Created At: …\nCompleted At: …\n…"}
//! ```
//!
//! A tool result carries no call id. Results follow their `PLANNER_RESPONSE` in
//! call order, so they are paired by position. `input_tokens` excludes cache reads.

use std::collections::VecDeque;
use std::path::Path;

use serde_json::{Value, json};

use super::shared::{
    Exchange, TokenUsage, ToolUse, Transcript, UsageCollector, capture_tool_output,
    dedup_sorted_capped, display_path, extract_content_text, extract_text_content, final_segment,
    finalize_action_text, normalize_tool_name, read_file_lossy, token_counter, truncate_str,
};

/// The step that replaces everything before it when agy compacts a conversation.
pub(crate) const CHECKPOINT_TYPE: &str = "CHECKPOINT";

fn entry_text(entry: &Value) -> String {
    for key in [
        "content",
        "text",
        "message",
        "response",
        "plannerResponse",
        "userInput",
        "input",
    ] {
        let text = extract_content_text(entry.get(key));
        if !text.trim().is_empty() && !text.trim_start().starts_with('{') {
            return text.trim().to_string();
        }
        if let Some(value) = entry.get(key) {
            let nested = extract_text_content(value);
            if !nested.trim().is_empty() {
                return nested.trim().to_string();
            }
        }
    }
    String::new()
}

/// What the user typed, without the metadata blocks agy appends for the model.
fn user_request(text: &str) -> &str {
    text.split_once("<USER_REQUEST>")
        .map(|(_, rest)| rest.split("</USER_REQUEST>").next().unwrap_or(rest))
        .unwrap_or(text)
        .trim()
}

/// Tool output without the `Created At:` / `Completed At:` lines before it.
fn result_text(entry: &Value) -> String {
    let text = entry
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| extract_content_text(entry.get("content")));
    let mut rest = text.as_str();
    for prefix in ["Created At: ", "Completed At: "] {
        if rest.starts_with(prefix) {
            rest = rest.split_once('\n').map_or("", |(_, rest)| rest);
        }
    }
    rest.trim().to_string()
}

fn tool_name(name: &str) -> &str {
    match name {
        "run_command" => "Bash",
        "view_file" => "Read",
        "write_to_file" => "Write",
        "replace_file_content" | "multi_replace_file_content" => "Edit",
        "find_by_name" | "list_dir" => "Glob",
        "search_web" => "WebSearch",
        "invoke_subagent" => "Agent",
        other => normalize_tool_name(other),
    }
}

fn arg<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| args.get(*key)?.as_str())
        .filter(|value| !value.is_empty())
}

#[derive(Default)]
struct Current {
    user: String,
    action: String,
    ts: String,
    tools: Vec<ToolUse>,
    files: Vec<String>,
    errors: Vec<Value>,
    /// Indices in `tools` of calls still awaiting their result.
    pending: VecDeque<usize>,
    last_was_error: bool,
    /// Where the text after the latest tool call starts in `action`.
    final_start: usize,
    tool_since_text: bool,
}

impl Current {
    fn flush_into(self, exchanges: &mut Vec<Exchange>) {
        if self.user.is_empty() && self.action.is_empty() && self.tools.is_empty() {
            return;
        }
        exchanges.push(Exchange {
            usage: None,
            position: exchanges.len() + 1,
            action: finalize_action_text(
                &self.action,
                &self.tools,
                &self.errors,
                self.last_was_error,
            ),
            final_text: final_segment(&self.action, self.final_start),
            user: self.user,
            files: dedup_sorted_capped(&self.files, 5),
            timestamp: self.ts,
            tools: self.tools,
            edits: Vec::new(),
            errors: self.errors,
            ended_on_error: self.last_was_error,
        });
    }
}

pub(crate) fn parse_antigravity_jsonl_with_usage(path: &Path) -> Result<Transcript, String> {
    let content = read_file_lossy(path)?;
    let mut usage = UsageCollector::default();
    let mut exchanges = Vec::new();
    let mut current = Current::default();

    for line in content.lines() {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        match entry_type {
            "USER_INPUT" => {
                let text = entry_text(&entry);
                let text = user_request(&text);
                if text.is_empty() {
                    continue;
                }
                std::mem::take(&mut current).flush_into(&mut exchanges);
                current.user = text.to_string();
                current.ts = ["created_at", "timestamp"]
                    .iter()
                    .find_map(|key| entry.get(*key)?.as_str())
                    .unwrap_or("")
                    .to_string();
            }
            "PLANNER_RESPONSE" => {
                if entry.get("output_tokens").is_some() {
                    let tokens = TokenUsage {
                        input: token_counter(&entry, "input_tokens"),
                        output: token_counter(&entry, "output_tokens"),
                        cache_read: token_counter(&entry, "cache_read_tokens"),
                        cache_write: 0,
                        reasoning: None,
                    };
                    usage.record(
                        tokens,
                        Some(tokens.input.saturating_add(tokens.cache_read)),
                        None,
                        entry.get("model").and_then(Value::as_str),
                        Some(exchanges.len()),
                    );
                }
                let text = entry_text(&entry);
                if !text.is_empty() {
                    if !current.action.is_empty() {
                        current.action.push('\n');
                    }
                    if std::mem::take(&mut current.tool_since_text) {
                        current.final_start = current.action.len();
                    }
                    current.action.push_str(&text);
                }
                current.pending.clear();
                for call in entry
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let raw_name = call.get("name").and_then(Value::as_str).unwrap_or("");
                    let name = tool_name(raw_name);
                    let args = &call["args"];
                    let file = arg(args, &["Path", "TargetFile", "AbsolutePath"])
                        .map(|file| display_path(file, None));
                    if let Some(file) = &file {
                        current.files.push(file.clone());
                    }
                    current.pending.push_back(current.tools.len());
                    current.tool_since_text = true;
                    current.last_was_error = false;
                    current.tools.push(ToolUse {
                        name: name.to_string(),
                        is_error: false,
                        file,
                        command: arg(args, &["CommandLine", "Query", "Pattern", "query"])
                            .map(str::to_string),
                        output: None,
                    });
                }
            }
            _ if entry.get("source").and_then(Value::as_str) == Some("MODEL") => {
                let Some(tool) = current
                    .pending
                    .pop_front()
                    .and_then(|index| current.tools.get_mut(index))
                else {
                    continue;
                };
                let output = result_text(&entry);
                tool.is_error = entry.get("status").and_then(Value::as_str) == Some("ERROR")
                    || entry
                        .get("exit_code")
                        .and_then(Value::as_i64)
                        .is_some_and(|code| code != 0);
                tool.output = capture_tool_output(&output);
                current.last_was_error = tool.is_error;
                if tool.is_error {
                    current.errors.push(json!({
                        "tool": tool.name,
                        "content": truncate_str(&output, 300),
                    }));
                }
            }
            _ => {}
        }
    }
    current.flush_into(&mut exchanges);
    Ok(usage.attach(exchanges))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(lines: &[Value]) -> Transcript {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript_full.jsonl");
        let body: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(&path, body.join("\n")).unwrap();
        parse_antigravity_jsonl_with_usage(&path).unwrap()
    }

    /// Steps as agy 1.6.4 writes them.
    #[test]
    fn pairs_results_with_calls_and_reads_usage() {
        let transcript = parse(&[
            json!({"source": "USER_EXPLICIT", "type": "USER_INPUT", "created_at": "2026-12-26T16:10:34Z",
                "content": "<USER_REQUEST>\nrun it\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: x.\n</ADDITIONAL_METADATA>"}),
            json!({"source": "SYSTEM_SDK", "type": "SYSTEM_MESSAGE", "content": "bootstrap"}),
            json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "model": "gemini-helium-low",
                "input_tokens": 100, "cache_read_tokens": 0, "output_tokens": 7, "tool_calls": [
                    {"name": "run_command", "args": {"CommandLine": "false"}},
                    {"name": "write_file", "args": {"Path": "/work/a.txt", "Content": "ok"}}]}),
            json!({"source": "MODEL", "type": "GENERIC", "status": "DONE", "exit_code": 1,
                "content": "Created At: a\nCompleted At: b\nCommand exited with code 1."}),
            json!({"source": "MODEL", "type": "GENERIC", "status": "DONE",
                "content": "Created At: a\nCompleted At: b\nCreated file."}),
            json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "model": "gemini-helium-low",
                "input_tokens": 10, "cache_read_tokens": 90, "output_tokens": 3, "content": "All done."}),
        ]);

        let [exchange] = transcript.exchanges.as_slice() else {
            panic!("one exchange, got {:?}", transcript.exchanges);
        };
        assert_eq!(exchange.user, "run it");
        assert_eq!(exchange.timestamp, "2026-12-26T16:10:34Z");
        assert_eq!(exchange.action, "All done.");
        assert_eq!(exchange.files, ["/work/a.txt"]);
        let [bash, write] = exchange.tools.as_slice() else {
            panic!("two tools, got {:?}", exchange.tools);
        };
        assert_eq!((bash.name.as_str(), bash.is_error), ("Bash", true));
        assert_eq!(bash.command.as_deref(), Some("false"));
        assert_eq!(bash.output.as_deref(), Some("Command exited with code 1."));
        assert_eq!((write.name.as_str(), write.is_error), ("Write", false));
        assert_eq!(write.output.as_deref(), Some("Created file."));

        let usage = transcript.usage.unwrap();
        assert_eq!(usage.model.as_deref(), Some("gemini-helium-low"));
        assert_eq!(usage.context_tokens, Some(100));
        assert_eq!(
            (
                usage.tokens.input,
                usage.tokens.cache_read,
                usage.tokens.output
            ),
            (110, 90, 10)
        );
        assert_eq!(exchange.usage, Some(usage.tokens));
    }

    /// Older versions: no `<USER_REQUEST>`, no counters, other tool names.
    #[test]
    fn older_steps_still_parse_without_usage() {
        let transcript = parse(&[
            json!({"type": "USER_INPUT", "timestamp": "t", "text": "look"}),
            json!({"source": "MODEL", "type": "PLANNER_RESPONSE", "tool_calls": [
                {"name": "view_file", "args": {"AbsolutePath": "/work/b.rs"}}]}),
            json!({"source": "MODEL", "type": "VIEW_FILE", "status": "ERROR", "error": "no such file"}),
        ]);
        let exchange = &transcript.exchanges[0];
        assert_eq!(exchange.user, "look");
        assert_eq!(exchange.tools[0].name, "Read");
        assert!(exchange.tools[0].is_error && exchange.ended_on_error);
        assert_eq!(exchange.tools[0].output.as_deref(), Some("no such file"));
        assert!(transcript.usage.is_none());
    }
}
