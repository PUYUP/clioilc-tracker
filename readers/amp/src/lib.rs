//! Reader for Ampcode (ampcode.com), which tracks agent sessions and threads.
//!
//! Amp stores thread history in cloud, but thread exports can be fetched
//! via `amp threads export <thread-id>` and cached in `~/.clioilc/amp/threads/`.
//!
//! Each thread export JSON contains:
//! - Thread ID (`T-...`)
//! - Environment and working directory
//! - Messages with user prompts, assistant responses, thinking, tool calls,
//!   tool results, and detailed token usage.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use clioilc_core::git;
use clioilc_core::reader::DatabaseSource;
use clioilc_core::usage::{
    Message, Prompt, Record, Status, TextBlock, TextKind, ToolCall, ToolResult, Usage,
};
use clioilc_core::{home_dir, Reader};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

/// Reader for Ampcode sessions and thread exports.
#[derive(Debug, Default, Clone, Copy)]
pub struct AmpReader;

impl Reader for AmpReader {
    fn name(&self) -> &'static str {
        "amp"
    }

    fn default_watch_dir(&self) -> Result<PathBuf> {
        Ok(home_dir()?.join(".clioilc").join("amp").join("threads"))
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["json"]
    }

    fn project_name(&self, relative: &Path) -> Option<String> {
        let parts: Vec<_> = relative.components().collect();
        if parts.len() > 1 {
            Some(parts[0].as_os_str().to_string_lossy().into_owned())
        } else {
            None
        }
    }

    fn parse_line(&self, line: &[u8]) -> Vec<Record> {
        // Amp exports are typically complete JSON objects. If a line is a full export:
        if line.starts_with(b"{")
            && (line.contains(&b"\"messages\""[0]) || line.contains(&b"\"threadId\""[0]))
        {
            if let Ok(export) = serde_json::from_slice::<AmpThreadExport>(line) {
                return export_to_records(&export)
                    .into_iter()
                    .map(|(_, r)| r)
                    .collect();
            }
        }
        Vec::new()
    }

    fn database(&self) -> Option<&dyn DatabaseSource> {
        Some(self)
    }
}

impl DatabaseSource for AmpReader {
    fn path(&self) -> Result<PathBuf> {
        let p = home_dir()?
            .join(".local")
            .join("share")
            .join("amp")
            .join("history.jsonl");
        if p.exists() {
            Ok(p)
        } else {
            Ok(home_dir()?.join(".clioilc").join("amp").join("threads"))
        }
    }

    fn read_since(
        &self,
        _path: &Path,
        cursor: i64,
        out: &mut dyn FnMut(Option<&str>, Record),
    ) -> Result<i64> {
        // Automatically sync and export any active threads that need updating
        let _ = sync_and_export_active_threads();

        let cache_dir = home_dir()?.join(".clioilc").join("amp").join("threads");
        if !cache_dir.exists() {
            return Ok(cursor);
        }

        let mut entries = Vec::new();
        if let Ok(dir) = std::fs::read_dir(&cache_dir) {
            for entry in dir.flatten() {
                let p = entry.path();
                if p.extension().is_some_and(|ext| ext == "json") {
                    if let Ok(meta) = entry.metadata() {
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs() as i64)
                            .unwrap_or(0);
                        entries.push((mtime, p));
                    }
                }
            }
        }

        entries.sort_by_key(|(mtime, _)| *mtime);
        let mut max_cursor = cursor;

        for (mtime, path) in entries {
            if mtime <= cursor && cursor > 0 {
                continue;
            }
            if let Ok(content) = std::fs::read(&path) {
                if let Ok(export) = serde_json::from_slice::<AmpThreadExport>(&content) {
                    let records = export_to_records(&export);
                    for (project, record) in records {
                        out(project.as_deref(), record);
                    }
                    if mtime > max_cursor {
                        max_cursor = mtime;
                    }
                }
            }
        }

        Ok(max_cursor)
    }
}

// ============================================================================
// Auto-Export & Discovery Pipeline
// ============================================================================

/// Returns timestamps of Amp's activity files for poll change detection.
pub fn poll_stamp() -> Vec<Option<SystemTime>> {
    let mut stamps = Vec::new();
    let Ok(home) = home_dir() else {
        return stamps;
    };

    // 1. history.jsonl
    let hist = home.join(".local/share/amp/history.jsonl");
    stamps.push(std::fs::metadata(hist).and_then(|m| m.modified()).ok());

    // 2. newest mtime among ~/.cache/amp/logs/threads/*.log
    let logs_dir = home.join(".cache/amp/logs/threads");
    let mut max_log_mtime = None;
    if let Ok(dir) = std::fs::read_dir(&logs_dir) {
        for entry in dir.flatten() {
            if entry.path().extension().is_some_and(|ext| ext == "log") {
                if let Ok(meta) = entry.metadata() {
                    if let Ok(mtime) = meta.modified() {
                        if max_log_mtime.is_none_or(|prev| mtime > prev) {
                            max_log_mtime = Some(mtime);
                        }
                    }
                }
            }
        }
    }
    stamps.push(max_log_mtime);

    // 3. last-threads directory mtime
    let last_threads = home.join(".local/share/amp/last-threads");
    stamps.push(
        std::fs::metadata(last_threads)
            .and_then(|m| m.modified())
            .ok(),
    );

    stamps
}

/// Discovers the Amp binary path.
pub fn find_amp_binary() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            let bin = dir.join("amp");
            if bin.is_file() {
                return Some(bin);
            }
        }
    }
    if let Ok(home) = home_dir() {
        let p1 = home.join(".local/bin/amp");
        if p1.is_file() {
            return Some(p1);
        }
        let p2 = home.join(".amp/bin/amp");
        if p2.is_file() {
            return Some(p2);
        }
    }
    None
}

/// Discovers active thread IDs from ~/.local/share/amp/last-threads/ and logs.
pub fn discover_thread_ids() -> Vec<String> {
    let mut ids = HashSet::new();
    let Ok(home) = home_dir() else {
        return Vec::new();
    };

    let last_threads_dir = home.join(".local/share/amp/last-threads");
    if let Ok(dir) = std::fs::read_dir(&last_threads_dir) {
        for entry in dir.flatten() {
            if let Ok(content) = std::fs::read_to_string(entry.path()) {
                let trimmed = content.trim().trim_matches('"');
                if trimmed.starts_with("T-") {
                    ids.insert(trimmed.to_string());
                }
            }
        }
    }

    let logs_dir = home.join(".cache/amp/logs/threads");
    if let Ok(dir) = std::fs::read_dir(&logs_dir) {
        for entry in dir.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|ext| ext == "log") {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    if stem.starts_with("T-") {
                        ids.insert(stem.to_string());
                    }
                }
            }
        }
    }

    let mut res: Vec<_> = ids.into_iter().collect();
    res.sort();
    res
}

/// Syncs and exports any active threads that are new or have updated logs.
pub fn sync_and_export_active_threads() -> Result<Vec<PathBuf>> {
    let amp_bin = match find_amp_binary() {
        Some(b) => b,
        None => return Ok(Vec::new()),
    };

    let home = home_dir()?;
    let cache_dir = home.join(".clioilc/amp/threads");
    std::fs::create_dir_all(&cache_dir)
        .with_context(|| format!("creating {}", cache_dir.display()))?;

    let thread_ids = discover_thread_ids();
    let mut exported = Vec::new();
    let logs_dir = home.join(".cache/amp/logs/threads");

    for thread_id in thread_ids {
        let target_path = cache_dir.join(format!("{thread_id}.json"));
        let log_path = logs_dir.join(format!("{thread_id}.log"));

        let needs_export = if !target_path.exists() {
            true
        } else if let Ok(log_meta) = std::fs::metadata(&log_path) {
            let log_mtime = log_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let target_mtime = std::fs::metadata(&target_path)
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);

            if log_mtime > target_mtime {
                // Debounce 2 seconds so we don't interrupt active streaming
                if let Ok(elapsed) = log_mtime.elapsed() {
                    elapsed >= Duration::from_secs(2)
                } else {
                    true
                }
            } else {
                false
            }
        } else {
            false
        };

        if needs_export {
            if let Ok(output) = Command::new(&amp_bin)
                .args(["threads", "export", &thread_id])
                .output()
            {
                if output.status.success()
                    && !output.stdout.is_empty()
                    && output.stdout.starts_with(b"{")
                {
                    let tmp_path = cache_dir.join(format!("{thread_id}.json.tmp"));
                    if std::fs::write(&tmp_path, &output.stdout).is_ok() {
                        let _ = std::fs::rename(&tmp_path, &target_path);
                        exported.push(target_path);
                    }
                }
            }
        }
    }

    Ok(exported)
}

// ============================================================================
// Amp Thread Export Data Model
// ============================================================================

#[derive(Debug, Deserialize)]
pub struct AmpThreadExport {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(rename = "threadId", default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub env: Option<AmpEnv>,
    #[serde(default)]
    pub meta: Option<AmpMeta>,
    #[serde(default)]
    pub messages: Vec<AmpMessage>,
}

#[derive(Debug, Deserialize)]
pub struct AmpEnv {
    #[serde(default)]
    pub initial: Option<AmpEnvInitial>,
}

#[derive(Debug, Deserialize)]
pub struct AmpEnvInitial {
    #[serde(rename = "workingDirectory", default)]
    pub working_directory: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AmpMeta {
    #[serde(rename = "agentMode", default)]
    pub agent_mode: Option<String>,
    #[serde(rename = "threadModel", default)]
    pub thread_model: Option<AmpThreadModel>,
}

#[derive(Debug, Deserialize)]
pub struct AmpThreadModel {
    pub model: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AmpMessage {
    pub role: String,
    #[serde(rename = "messageId", default)]
    pub message_id: Option<Value>,
    #[serde(rename = "protocolMessageID", default)]
    pub protocol_message_id: Option<String>,
    #[serde(rename = "createdAt", default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub usage: Option<AmpUsage>,
    #[serde(default)]
    pub content: Vec<AmpContent>,
}

#[derive(Debug, Deserialize)]
pub struct AmpUsage {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(rename = "inputTokens", default)]
    pub input_tokens: Option<u64>,
    #[serde(rename = "outputTokens", default)]
    pub output_tokens: Option<u64>,
    #[serde(rename = "totalInputTokens", default)]
    pub total_input_tokens: Option<u64>,
    #[serde(rename = "cacheReadInputTokens", default)]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(rename = "cacheCreationInputTokens", default)]
    pub cache_creation_input_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct AmpContent {
    #[serde(rename = "type")]
    pub kind: String,
    // For text
    #[serde(default)]
    pub text: Option<String>,
    // For thinking
    #[serde(default)]
    pub thinking: Option<String>,
    // For tool_use
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub input: Option<Value>,
    // For tool_result
    #[serde(rename = "toolUseID", default)]
    pub tool_use_id: Option<String>,
    #[serde(default)]
    pub run: Option<Value>,
}

// ============================================================================
// Record Transformation
// ============================================================================

/// Converts an AmpThreadExport into standard Clioilc records with their project.
pub fn export_to_records(export: &AmpThreadExport) -> Vec<(Option<String>, Record)> {
    let session_id = export
        .id
        .as_deref()
        .or(export.thread_id.as_deref())
        .unwrap_or("unknown_session");

    let raw_cwd = export
        .env
        .as_ref()
        .and_then(|e| e.initial.as_ref())
        .and_then(|i| i.working_directory.as_deref())
        .unwrap_or("");
    let cwd_clean = raw_cwd.strip_prefix("file://").unwrap_or(raw_cwd);
    let project = if cwd_clean.is_empty() {
        None
    } else {
        Some(to_project_name(cwd_clean))
    };

    let fallback_model = export
        .meta
        .as_ref()
        .and_then(|m| m.thread_model.as_ref())
        .and_then(|tm| tm.model.as_deref())
        .or_else(|| export.meta.as_ref().and_then(|m| m.agent_mode.as_deref()))
        .unwrap_or("amp-model");

    let mut records = Vec::new();

    for (idx, msg) in export.messages.iter().enumerate() {
        let msg_id = msg
            .protocol_message_id
            .clone()
            .or_else(|| msg.message_id.as_ref().map(|v| v.to_string()))
            .unwrap_or_else(|| format!("msg_{idx}"));

        let line_id = format!("{session_id}_{msg_id}");

        let ts = msg
            .created_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);

        match msg.role.as_str() {
            "user" => {
                let mut prompt_texts = Vec::new();

                for block in &msg.content {
                    if block.kind == "text" {
                        if let Some(txt) = &block.text {
                            if !txt.trim().is_empty() {
                                prompt_texts.push(txt.trim().to_string());
                            }
                        }
                    } else if block.kind == "tool_result" {
                        if let Some(tool_call_id) = &block.tool_use_id {
                            let (is_error, error_text, output) =
                                parse_tool_result_run(block.run.as_ref());
                            let (commits, prs) = if is_error {
                                (Vec::new(), Vec::new())
                            } else {
                                (git::parse_output(&output), git::parse_prs(&output))
                            };

                            records.push((
                                project.clone(),
                                Record::ToolResult(ToolResult {
                                    tool_call_id: tool_call_id.clone(),
                                    is_error,
                                    error_text,
                                    timestamp: Some(ts),
                                    commits,
                                    prs,
                                }),
                            ));
                        }
                    }
                }

                if !prompt_texts.is_empty() {
                    records.push((
                        project.clone(),
                        Record::Prompt(Prompt {
                            id: msg_id.clone(),
                            session_id: session_id.to_string(),
                            is_subagent: false,
                            timestamp: ts,
                            text: prompt_texts.join("\n\n"),
                            branch: None,
                        }),
                    ));
                }
            }
            "assistant" => {
                let mut blocks = Vec::new();
                let mut tool_calls = Vec::new();

                for block in &msg.content {
                    match block.kind.as_str() {
                        "text" => {
                            if let Some(txt) = &block.text {
                                blocks.push(TextBlock {
                                    kind: TextKind::Text,
                                    text: txt.clone(),
                                });
                            }
                        }
                        "thinking" => {
                            if let Some(th) = &block.thinking {
                                blocks.push(TextBlock {
                                    kind: TextKind::Thinking,
                                    text: th.clone(),
                                });
                            }
                        }
                        "tool_use" => {
                            if let Some(cid) = &block.id {
                                let raw_name = block.name.as_deref().unwrap_or("unknown");
                                let canonical_name = map_tool_name(raw_name);
                                let (summary, workdir) =
                                    extract_tool_summary(raw_name, block.input.as_ref());

                                let git_dirs = if canonical_name == "Bash" && !summary.is_empty() {
                                    let dir = workdir.as_deref().unwrap_or(cwd_clean);
                                    let dir_opt = if dir.is_empty() { None } else { Some(dir) };
                                    git::commit_dirs(&summary, dir_opt)
                                } else {
                                    Vec::new()
                                };

                                tool_calls.push(ToolCall {
                                    id: cid.clone(),
                                    name: canonical_name.to_string(),
                                    full_name: raw_name.to_string(),
                                    summary,
                                    git_dirs,
                                });
                            }
                        }
                        _ => {}
                    }
                }

                let raw_model = msg
                    .usage
                    .as_ref()
                    .and_then(|u| u.model.as_deref())
                    .unwrap_or(fallback_model);
                let model = sanitize_model_label(raw_model);

                let usage = if let Some(u) = &msg.usage {
                    let total_in = u.total_input_tokens.unwrap_or(0);
                    let cache_read = u.cache_read_input_tokens.unwrap_or(0);
                    let cache_write = u.cache_creation_input_tokens.unwrap_or(0);
                    let input = u.input_tokens.unwrap_or_else(|| {
                        total_in.saturating_sub(cache_read.saturating_add(cache_write))
                    });
                    let output = u.output_tokens.unwrap_or(0);
                    Usage {
                        input,
                        cache_write,
                        cache_read,
                        output,
                        cache_write_5m: None,
                        cache_write_1h: None,
                    }
                } else {
                    Usage::default()
                };

                records.push((
                    project.clone(),
                    Record::Message(Message {
                        id: msg_id.clone(),
                        line_id,
                        session_id: session_id.to_string(),
                        is_subagent: false,
                        timestamp: ts,
                        model,
                        status: Status::Ok,
                        usage,
                        speed: None,
                        blocks,
                        tool_calls,
                        branch: None,
                    }),
                ));
            }
            _ => {}
        }
    }

    records
}

// ============================================================================
// Helpers
// ============================================================================

/// Claude Code style project name: `/Users/me/repo` -> `-Users-me-repo`.
fn to_project_name(path: &str) -> String {
    let mut s = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' {
            s.push(b as char);
        } else {
            s.push('-');
        }
    }
    s
}

/// Shareable label validator: alphanumeric, `_-.<>`, max 64 chars.
fn sanitize_model_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || b"_-.<>".contains(&b) {
            out.push(b as char);
        } else {
            out.push('-');
        }
    }
    if out.len() > 64 {
        out.truncate(64);
    }
    if out.is_empty() {
        "amp-model".to_string()
    } else {
        out
    }
}

/// Map raw tool names to canonical names per `docs/readers.md`.
fn map_tool_name(raw: &str) -> &'static str {
    match raw {
        "shell_command" | "code_exec" | "bash" | "exec" => "Bash",
        "read_file" | "read" => "Read",
        "edit_file" | "edit" => "Edit",
        "write_file" | "write" => "Write",
        "grep" | "search" => "Grep",
        "glob" | "list_dir" => "Glob",
        "web_search" => "WebSearch",
        "web_fetch" => "WebFetch",
        _ => "tool",
    }
}

/// Extracts (summary, workdir) from a tool input value.
fn extract_tool_summary(name: &str, input: Option<&Value>) -> (String, Option<String>) {
    let Some(input) = input else {
        return (String::new(), None);
    };

    let workdir = input
        .get("workdir")
        .and_then(|v| v.as_str())
        .map(String::from);

    let summary = match name {
        "shell_command" | "bash" | "exec" => input
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        "code_exec" => {
            let code = input.get("code").and_then(|v| v.as_str()).unwrap_or("");
            code.lines().next().unwrap_or("").to_string()
        }
        "read_file" | "edit_file" | "write_file" | "read" | "edit" | "write" => input
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        "grep" | "search" => input
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        _ => {
            // First string value found
            if let Some(obj) = input.as_object() {
                obj.values()
                    .find_map(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            } else {
                String::new()
            }
        }
    };

    (summary, workdir)
}

/// Parses the `run` object of a tool_result to determine error status and output text.
fn parse_tool_result_run(run: Option<&Value>) -> (bool, Option<String>, String) {
    let Some(run) = run else {
        return (false, None, String::new());
    };

    let is_err_status = run.get("status").and_then(|v| v.as_str()) == Some("error");

    let result = run.get("result");
    let mut output = String::new();
    let mut exit_code = None;

    if let Some(res) = result {
        if let Some(s) = res.as_str() {
            output.push_str(s);
        } else if let Some(arr) = res.as_array() {
            for item in arr {
                if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                    output.push_str(t);
                } else if let Some(err) = item.get("error").and_then(|v| v.as_str()) {
                    output.push_str(err);
                }
            }
        } else if let Some(obj) = res.as_object() {
            if let Some(out) = obj.get("output").and_then(|v| v.as_str()) {
                output.push_str(out);
            }
            if let Some(code) = obj.get("exitCode").and_then(|v| v.as_i64()) {
                exit_code = Some(code);
            }
            if let Some(err) = obj.get("error").and_then(|v| v.as_str()) {
                if !output.is_empty() {
                    output.push('\n');
                }
                output.push_str(err);
            }
        }
    }

    if let Some(err) = run.get("error").and_then(|v| v.as_str()) {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(err);
    }

    let is_error = is_err_status || exit_code.is_some_and(|c| c != 0);
    let error_text = if is_error && !output.is_empty() {
        Some(output.clone())
    } else {
        None
    };

    (is_error, error_text, output)
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_amp_export_parsing() {
        let sample = r#"{
            "id": "T-sample-123",
            "env": {
                "initial": {
                    "workingDirectory": "file:///Users/pointilis/project"
                }
            },
            "meta": {
                "agentMode": "anthropic/claude-3-7-sonnet"
            },
            "messages": [
                {
                    "role": "user",
                    "content": [{"type": "text", "text": "hello amp"}],
                    "createdAt": "2026-11-29T10:00:00Z",
                    "protocolMessageID": "M-user-1"
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "thinking", "thinking": "Let me reply."},
                        {"type": "text", "text": "Hello there!"},
                        {
                            "type": "tool_use",
                            "id": "TU-1",
                            "name": "shell_command",
                            "input": {"command": "git status"}
                        }
                    ],
                    "createdAt": "2026-11-29T10:00:05Z",
                    "protocolMessageID": "M-asst-1",
                    "usage": {
                        "model": "anthropic/claude-3-7-sonnet",
                        "inputTokens": 100,
                        "outputTokens": 50,
                        "totalInputTokens": 100,
                        "cacheReadInputTokens": 0,
                        "cacheCreationInputTokens": 0
                    }
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "toolUseID": "TU-1",
                            "run": {
                                "status": "done",
                                "result": {"output": "On branch main\nnothing to commit", "exitCode": 0}
                            }
                        }
                    ],
                    "createdAt": "2026-11-29T10:00:06Z",
                    "protocolMessageID": "M-user-2"
                }
            ]
        }"#;

        let export: AmpThreadExport = serde_json::from_str(sample).expect("valid json");
        let records = export_to_records(&export);
        assert_eq!(records.len(), 3);

        let project = Some("-Users-pointilis-project");
        let raw_records: Vec<_> = records.into_iter().map(|(_, r)| r).collect();
        clioilc_core::contract::assert_conforms("amp", project, &raw_records);
    }

    #[test]
    fn test_real_amp_thread_export() {
        let export_path = Path::new("/Users/pointilis/Downloads/amp-thread-export-T-01a225ad-fbc5-7780-ac3f-1e55626f4b98.json");
        if !export_path.exists() {
            return;
        }
        let content = std::fs::read(export_path).expect("reading real export");
        let export: AmpThreadExport =
            serde_json::from_slice(&content).expect("parsing real export");
        let records = export_to_records(&export);
        assert!(!records.is_empty(), "records should not be empty");

        let project = Some("-Users-pointilis");
        let raw_records: Vec<_> = records.into_iter().map(|(_, r)| r).collect();
        clioilc_core::contract::assert_conforms("amp", project, &raw_records);
    }
}
