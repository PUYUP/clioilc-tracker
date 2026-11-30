//! Reader for Cline (VS Code extension), which keeps session metadata in
//! a SQLite database at `~/.cline/data/db/sessions.db` (or `~/.cline/db/sessions.db`)
//! and session transcripts in JSON files (`<session_id>.messages.json`).
//!
//! Tool names are mapped to canonical names (e.g. `run_commands` -> `Bash`,
//! `editor` -> `Edit`, `read_files` -> `Read`, etc.) following `docs/readers.md`.

use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use clioilc_core::git;
use clioilc_core::reader::DatabaseSource;
use clioilc_core::usage::{
    Message, Prompt, Record, Status, TextBlock, TextKind, ToolCall, ToolResult, Usage,
};
use clioilc_core::{home_dir, Reader};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Reader for Cline VS Code extension.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClineReader;

impl Reader for ClineReader {
    fn name(&self) -> &'static str {
        "cline"
    }

    fn default_watch_dir(&self) -> Result<PathBuf> {
        Ok(home_dir()?.join(".cline"))
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["db", "json"]
    }

    fn database(&self) -> Option<&dyn DatabaseSource> {
        Some(self)
    }
}

impl DatabaseSource for ClineReader {
    fn path(&self) -> Result<PathBuf> {
        let base = self.default_watch_dir()?;
        let p1 = base.join("data").join("db").join("sessions.db");
        if p1.is_file() {
            return Ok(p1);
        }
        let p2 = base.join("db").join("sessions.db");
        if p2.is_file() {
            return Ok(p2);
        }
        Ok(p1)
    }

    fn read_since(
        &self,
        path: &Path,
        cursor: i64,
        out: &mut dyn FnMut(Option<&str>, Record),
    ) -> Result<i64> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening {} read-only", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;

        let mut stmt = conn.prepare_cached(
            "SELECT session_id, cwd, workspace_root, model, messages_path,
                    COALESCE(CAST(strftime('%s', updated_at) AS INTEGER), CAST(strftime('%s', started_at) AS INTEGER), 0) AS mod_ts
             FROM sessions
             WHERE COALESCE(CAST(strftime('%s', updated_at) AS INTEGER), CAST(strftime('%s', started_at) AS INTEGER), 0) > ?1
             ORDER BY mod_ts ASC",
        )?;

        let rows = stmt.query_map([cursor], |r| {
            Ok(SessionRow {
                session_id: r.get(0)?,
                cwd: r.get(1)?,
                workspace_root: r.get(2)?,
                model: r.get(3)?,
                messages_path: r.get(4)?,
                mod_ts: r.get(5)?,
            })
        })?;

        let mut new_cursor = cursor;
        for item in rows {
            let row = item?;
            let project = if !row.workspace_root.trim().is_empty() {
                project_name(&row.workspace_root)
            } else if !row.cwd.trim().is_empty() {
                project_name(&row.cwd)
            } else {
                "-".to_string()
            };

            let messages_file = find_messages_file(path, &row);
            if let Some(msg_path) = messages_file {
                if let Err(e) = read_session_messages(&msg_path, &row, Some(&project), out) {
                    eprintln!(
                        "[cline] error reading messages from {}: {e:#}",
                        msg_path.display()
                    );
                }
            }

            if row.mod_ts > new_cursor {
                new_cursor = row.mod_ts;
            }
        }

        Ok(new_cursor)
    }
}

struct SessionRow {
    session_id: String,
    cwd: String,
    workspace_root: String,
    model: String,
    messages_path: Option<String>,
    mod_ts: i64,
}

/// Locate the messages JSON file for a session.
fn find_messages_file(db_path: &Path, row: &SessionRow) -> Option<PathBuf> {
    if let Some(ref mp) = row.messages_path {
        let p = PathBuf::from(mp);
        if p.is_file() {
            return Some(p);
        }
    }

    // Try relative to DB path: ~/.cline/data/db/sessions.db -> ~/.cline/data/sessions/<id>/<id>.messages.json
    if let Some(db_dir) = db_path.parent() {
        let parent = db_dir.parent().unwrap_or(db_dir);
        let cand1 = parent
            .join("sessions")
            .join(&row.session_id)
            .join(format!("{}.messages.json", row.session_id));
        if cand1.is_file() {
            return Some(cand1);
        }
        let cand2 = db_dir
            .join("sessions")
            .join(&row.session_id)
            .join(format!("{}.messages.json", row.session_id));
        if cand2.is_file() {
            return Some(cand2);
        }
    }

    None
}

/// Format project name according to Claude/Devin convention (`/foo/bar` -> `-foo-bar`).
pub fn project_name(dir: &str) -> String {
    let trimmed = dir.trim_end_matches('/');
    if trimmed.is_empty() {
        return "-".to_string();
    }
    trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Read messages from a `.messages.json` file and output Records.
fn read_session_messages(
    msg_path: &Path,
    session: &SessionRow,
    project: Option<&str>,
    out: &mut dyn FnMut(Option<&str>, Record),
) -> Result<()> {
    let content = std::fs::read_to_string(msg_path)
        .with_context(|| format!("reading {}", msg_path.display()))?;
    let val: Value = serde_json::from_str(&content)
        .with_context(|| format!("parsing JSON from {}", msg_path.display()))?;

    let messages = match &val {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(obj) => obj
            .get("messages")
            .and_then(|m| m.as_array())
            .map(|a| a.as_slice())
            .unwrap_or(&[]),
        _ => &[],
    };

    let effective_cwd = if !session.cwd.trim().is_empty() {
        &session.cwd
    } else {
        &session.workspace_root
    };

    for (idx, msg) in messages.iter().enumerate() {
        let records = parse_message(msg, &session.session_id, &session.model, effective_cwd, idx);
        for record in records {
            out(project, record);
        }
    }

    Ok(())
}

/// Parse one message item from `messages` array.
fn parse_message(
    msg: &Value,
    session_id: &str,
    fallback_model: &str,
    cwd: &str,
    idx: usize,
) -> Vec<Record> {
    let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or_default();
    let ts_ms = msg.get("ts").and_then(|t| t.as_i64());
    let timestamp = ts_ms
        .and_then(|ms| Utc.timestamp_millis_opt(ms).single())
        .unwrap_or_else(Utc::now);

    let raw_id = msg
        .get("id")
        .and_then(|i| i.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .unwrap_or_else(|| format!("{session_id}#{idx}"));

    let content_arr = msg.get("content").and_then(|c| c.as_array());

    match role {
        "user" => {
            let mut out = Vec::new();
            if let Some(contents) = content_arr {
                for c in contents {
                    let ctype = c.get("type").and_then(|t| t.as_str()).unwrap_or_default();
                    if ctype == "text" {
                        let raw_text = c.get("text").and_then(|t| t.as_str()).unwrap_or_default();
                        if let Some(prompt_text) = extract_prompt_text(raw_text) {
                            out.push(Record::Prompt(Prompt {
                                id: raw_id.clone(),
                                session_id: session_id.to_string(),
                                is_subagent: false,
                                timestamp,
                                text: prompt_text,
                                branch: None,
                            }));
                        }
                    } else if ctype == "tool_result" {
                        if let Some(tool_res) = parse_tool_result(c, timestamp) {
                            out.push(Record::ToolResult(tool_res));
                        }
                    }
                }
            }
            out
        }
        "assistant" => {
            let model = msg
                .get("modelInfo")
                .and_then(|m| m.get("id"))
                .and_then(|id| id.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(fallback_model);

            let metrics = msg.get("metrics").unwrap_or(&Value::Null);
            let usage = Usage {
                input: metrics
                    .get("inputTokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cache_write: metrics
                    .get("cacheWriteTokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cache_read: metrics
                    .get("cacheReadTokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                output: metrics
                    .get("outputTokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cache_write_5m: None,
                cache_write_1h: None,
            };

            let mut blocks = Vec::new();
            let mut tool_calls = Vec::new();

            if let Some(contents) = content_arr {
                for c in contents {
                    let ctype = c.get("type").and_then(|t| t.as_str()).unwrap_or_default();
                    if ctype == "text" {
                        let t = c.get("text").and_then(|s| s.as_str()).unwrap_or_default();
                        if !t.trim().is_empty() {
                            blocks.push(TextBlock {
                                kind: TextKind::Text,
                                text: t.to_string(),
                            });
                        }
                    } else if ctype == "tool_use" {
                        if let Some(tc) = parse_tool_call(c, cwd) {
                            tool_calls.push(tc);
                        }
                    }
                }
            }

            // Also check for top-level thinking if present
            if let Some(th) = msg
                .get("thinking")
                .and_then(|t| t.as_str())
                .filter(|t| !t.trim().is_empty())
            {
                blocks.insert(
                    0,
                    TextBlock {
                        kind: TextKind::Thinking,
                        text: th.to_string(),
                    },
                );
            }

            vec![Record::Message(Message {
                id: raw_id.clone(),
                line_id: raw_id,
                session_id: session_id.to_string(),
                is_subagent: false,
                timestamp,
                model: model.to_string(),
                status: Status::Ok,
                usage,
                speed: None,
                blocks,
                tool_calls,
                branch: None,
            })]
        }
        _ => Vec::new(),
    }
}

/// Extract human prompt text, stripping `<user_input...>` tags and skipping hooks/system markers.
fn extract_prompt_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Skip automated hooks or system contexts
    if trimmed.starts_with("<hook_context") || trimmed.starts_with("<system") {
        return None;
    }

    if let Some(start) = trimmed.find("<user_input") {
        if let Some(close_tag_end) = trimmed[start..].find('>') {
            let after_open = &trimmed[start + close_tag_end + 1..];
            if let Some(end) = after_open.find("</user_input>") {
                let inner = after_open[..end].trim();
                if !inner.is_empty() {
                    return Some(inner.to_string());
                }
            } else {
                let inner = after_open.trim();
                if !inner.is_empty() {
                    return Some(inner.to_string());
                }
            }
        }
    }

    Some(trimmed.to_string())
}

/// Map Cline tool name to canonical name.
fn canonical_tool_name(name: &str) -> &'static str {
    match name {
        "run_commands" | "execute_command" => "Bash",
        "editor" | "apply_diff" | "replace_in_file" => "Edit",
        "write_to_file" => "Write",
        "read_files" | "read_file" => "Read",
        "search_codebase" | "grep_search" | "search_files" => "Grep",
        "list_files" | "list_code_definition_names" => "Glob",
        "ask_question" | "ask_followup_question" => "AskUserQuestion",
        "fetch_web_content" | "browser_action" => "WebFetch",
        "use_mcp_tool" => "mcp",
        _ => "other",
    }
}

/// Parse a tool_use block into ToolCall.
fn parse_tool_call(c: &Value, cwd: &str) -> Option<ToolCall> {
    let id = c
        .get("id")
        .and_then(|i| i.as_str())
        .filter(|s| !s.trim().is_empty())?
        .to_string();

    let raw_name = c
        .get("name")
        .and_then(|n| n.as_str())
        .filter(|s| !s.trim().is_empty())?
        .to_string();

    let cname = canonical_tool_name(&raw_name);
    let full_name = raw_name.clone();

    let input = c.get("input").unwrap_or(&Value::Null);

    let mut summary = String::new();
    let mut git_dirs = Vec::new();

    match cname {
        "Bash" => {
            if let Some(cmds) = input.get("commands").and_then(|v| v.as_array()) {
                let joined = cmds
                    .iter()
                    .filter_map(|cmd| cmd.as_str())
                    .collect::<Vec<_>>()
                    .join(" && ");
                summary = joined;
            } else if let Some(cmd) = input.get("command").and_then(|v| v.as_str()) {
                summary = cmd.to_string();
            }
            if !summary.is_empty() {
                git_dirs = git::commit_dirs(&summary, Some(cwd));
            }
        }
        "Edit" | "Write" => {
            if let Some(p) = input.get("path").and_then(|v| v.as_str()) {
                summary = p.to_string();
            } else if let Some(p) = input.get("file_path").and_then(|v| v.as_str()) {
                summary = p.to_string();
            }
        }
        "Read" => {
            if let Some(paths) = input.get("paths").and_then(|v| v.as_array()) {
                summary = paths
                    .iter()
                    .filter_map(|p| p.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
            } else if let Some(p) = input.get("path").and_then(|v| v.as_str()) {
                summary = p.to_string();
            }
        }
        "Grep" => {
            if let Some(q) = input.get("query").and_then(|v| v.as_str()) {
                summary = q.to_string();
            } else if let Some(p) = input.get("pattern").and_then(|v| v.as_str()) {
                summary = p.to_string();
            }
        }
        "Glob" => {
            if let Some(p) = input.get("path").and_then(|v| v.as_str()) {
                summary = p.to_string();
            }
        }
        "AskUserQuestion" => {
            if let Some(q) = input.get("question").and_then(|v| v.as_str()) {
                summary = q.to_string();
            }
        }
        "WebFetch" => {
            if let Some(u) = input.get("url").and_then(|v| v.as_str()) {
                summary = u.to_string();
            }
        }
        _ => {
            // First string parameter as summary if available
            if let Some(obj) = input.as_object() {
                for (_k, v) in obj {
                    if let Some(s) = v.as_str() {
                        summary = s.to_string();
                        break;
                    }
                }
            }
        }
    }

    Some(ToolCall {
        id,
        name: cname.to_string(),
        full_name,
        summary,
        git_dirs,
    })
}

/// Parse a tool_result block into ToolResult.
fn parse_tool_result(c: &Value, timestamp: DateTime<Utc>) -> Option<ToolResult> {
    let tool_call_id = c
        .get("tool_use_id")
        .or_else(|| c.get("id"))
        .and_then(|i| i.as_str())
        .filter(|s| !s.trim().is_empty())?
        .to_string();

    let mut is_error = c.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut output = String::new();

    if let Some(content) = c.get("content") {
        match content {
            Value::String(s) => {
                output.push_str(s);
            }
            Value::Array(items) => {
                for item in items {
                    if let Some(obj) = item.as_object() {
                        if let Some(false) = obj.get("success").and_then(|v| v.as_bool()) {
                            is_error = true;
                        }
                        if let Some(err) = obj.get("error").and_then(|v| v.as_str()) {
                            if !err.is_empty() {
                                is_error = true;
                                if !output.is_empty() {
                                    output.push('\n');
                                }
                                output.push_str(err);
                            }
                        }
                        if let Some(res) = obj.get("result").and_then(|v| v.as_str()) {
                            if !res.is_empty() {
                                if !output.is_empty() {
                                    output.push('\n');
                                }
                                output.push_str(res);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let (commits, prs) = if is_error {
        (Vec::new(), Vec::new())
    } else {
        (git::parse_output(&output), git::parse_prs(&output))
    };

    Some(ToolResult {
        tool_call_id,
        is_error,
        error_text: is_error.then_some(output).filter(|t| !t.is_empty()),
        timestamp: Some(timestamp),
        commits,
        prs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn project_name_matches_convention() {
        assert_eq!(
            project_name("/Volumes/SSD1/Private/clioilc/tracker"),
            "-Volumes-SSD1-Private-clioilc-tracker"
        );
        assert_eq!(project_name("/home/user/project/"), "-home-user-project");
        assert_eq!(project_name(""), "-");
    }

    #[test]
    fn records_follow_the_contract() {
        let msg_json = json!({
            "id": "msg_001",
            "role": "assistant",
            "ts": 1795692402022_i64,
            "modelInfo": {
                "id": "deepseek-v4.1-flash-1017",
                "provider": "openai-compatible"
            },
            "metrics": {
                "inputTokens": 3010,
                "outputTokens": 124,
                "cacheReadTokens": 100,
                "cacheWriteTokens": 50
            },
            "content": [
                {
                    "type": "text",
                    "text": "I'll analyze the code."
                },
                {
                    "type": "tool_use",
                    "id": "call_123",
                    "name": "run_commands",
                    "input": {
                        "commands": ["cd /Volumes/SSD1/Private/0xa09f/irc && git commit -m 'Initial commit'"]
                    }
                }
            ]
        });

        let records = parse_message(
            &msg_json,
            "s_001",
            "deepseek-v4.1-flash-1017",
            "/Volumes/SSD1/Private/0xa09f/irc",
            0,
        );

        assert_eq!(records.len(), 1);
        clioilc_core::contract::assert_conforms("cline", Some("-test-project"), &records);

        // ToolResult test
        let result_json = json!({
            "id": "msg_002",
            "role": "user",
            "ts": 1795692403000_i64,
            "content": [
                {
                    "type": "tool_result",
                    "tool_use_id": "call_123",
                    "content": [
                        {
                            "query": "git commit -m 'Initial commit'",
                            "result": "[main 3c514b0] Initial commit\n 1 file changed, 10 insertions(+)",
                            "success": true
                        }
                    ]
                }
            ]
        });

        let res_records = parse_message(
            &result_json,
            "s_001",
            "deepseek-v4.1-flash-1017",
            "/Volumes/SSD1/Private/0xa09f/irc",
            1,
        );

        assert_eq!(res_records.len(), 1);
        clioilc_core::contract::assert_conforms("cline", Some("-test-project"), &res_records);

        // Prompt test
        let prompt_json = json!({
            "id": "msg_000",
            "role": "user",
            "ts": 1795692401000_i64,
            "content": [
                {
                    "type": "text",
                    "text": "<user_input mode=\"act\">diskusi saja:\nbagaimana sistem ini menghandle ribuan koneksi</user_input>"
                }
            ]
        });

        let prompt_records = parse_message(
            &prompt_json,
            "s_001",
            "deepseek-v4.1-flash-1017",
            "/Volumes/SSD1/Private/0xa09f/irc",
            2,
        );

        assert_eq!(prompt_records.len(), 1);
        clioilc_core::contract::assert_conforms("cline", Some("-test-project"), &prompt_records);
        if let Record::Prompt(p) = &prompt_records[0] {
            assert_eq!(
                p.text,
                "diskusi saja:\nbagaimana sistem ini menghandle ribuan koneksi"
            );
        } else {
            panic!("expected Record::Prompt");
        }
    }
}
