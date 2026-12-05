//! Reader for GitHub Copilot CLI / Agent Host sessions in `~/.copilot`
//! (or `$COPILOT_HOME`).
//!
//! Copilot indexes sessions in `~/.copilot/session-store.db` (`sessions` table)
//! and writes each session's full event log to
//! `~/.copilot/session-state/<session_id>/events.jsonl` (alongside
//! `workspace.yaml`). Token usage is emitted in `session.usage_record` events
//! keyed by `apiCallId`, separate from `assistant.message` events (and one
//! `apiCallId` may span multiple `assistant.message` lines). Because a single
//! line cannot produce a complete record, this reader is database-driven and
//! reads updated sessions whole, in order, using deterministic IDs from the
//! event log so re-reading is safe.
//!
//! Older sessions that predate `session-store.db` (present only under
//! `session-state/<id>/events.jsonl`) are also discovered by scanning
//! `session-state/` for `events.jsonl` files modified at or after the cursor.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use clioilc_core::git;
use clioilc_core::reader::DatabaseSource;
use clioilc_core::usage::{
    Message, Prompt, Record, Status, TextBlock, TextKind, ToolCall, ToolResult, Usage,
};
use clioilc_core::{home_dir, Reader};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Max bytes of tool output kept to look for commits, PRs, and error text.
const OUTPUT_PREFIX: usize = 16_384;
/// Max bytes of error output kept (the store truncates further after redaction).
const ERROR_PREFIX: usize = 4_096;

/// Reader for GitHub Copilot CLI sessions in `~/.copilot` (or `$COPILOT_HOME`).
#[derive(Debug, Default, Clone, Copy)]
pub struct CopilotReader;

impl Reader for CopilotReader {
    fn name(&self) -> &'static str {
        "copilot"
    }

    fn default_watch_dir(&self) -> Result<PathBuf> {
        Ok(copilot_home()?.join("session-state"))
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["jsonl"]
    }

    fn database(&self) -> Option<&dyn DatabaseSource> {
        Some(self)
    }
}

fn copilot_home() -> Result<PathBuf> {
    match std::env::var_os("COPILOT_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(home_dir()?.join(".copilot")),
    }
}

impl DatabaseSource for CopilotReader {
    fn path(&self) -> Result<PathBuf> {
        Ok(copilot_home()?.join("session-store.db"))
    }

    fn read_since(
        &self,
        path: &Path,
        cursor: i64,
        out: &mut dyn FnMut(Option<&str>, Record),
    ) -> Result<i64> {
        let base_dir = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| copilot_home().unwrap_or_default());
        let state_dir = base_dir.join("session-state");

        let mut sessions: Vec<SessionMeta> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        if path.exists() {
            let conn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .with_context(|| format!("opening {} read-only", path.display()))?;
            conn.busy_timeout(std::time::Duration::from_secs(10))?;
            // Every indexed session counts as seen, even one skipped by the
            // cursor, so the scan below never re-reads it without its DB
            // metadata (cwd, branch).
            for s in load_db_sessions(&conn, &state_dir)? {
                seen_ids.insert(s.id.clone());
                if s.updated_ms >= cursor {
                    sessions.push(s);
                }
            }
        }

        // Also discover sessions under session-state/ not yet in session-store.db
        // (e.g. older sessions predating the SQLite index, or if DB is absent).
        if state_dir.is_dir() {
            for s in scan_state_dir(&state_dir, cursor, &seen_ids)? {
                sessions.push(s);
            }
        }

        sessions.sort_by(|a, b| {
            a.updated_ms
                .cmp(&b.updated_ms)
                .then_with(|| a.id.cmp(&b.id))
        });

        let mut next = cursor;
        let mut unknown = 0u64;
        for meta in &sessions {
            next = next.max(meta.updated_ms);
            match read_session(meta, out) {
                Ok(n) => unknown += n,
                Err(e) if is_not_found(&e) => {}
                Err(e) => eprintln!("[copilot] {}: {e:#}", meta.events_path.display()),
            }
        }
        if unknown > 0 {
            eprintln!("[copilot] {unknown} malformed line(s) in events.jsonl were skipped");
        }
        Ok(next)
    }
}

fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

#[derive(Debug, Clone)]
struct SessionMeta {
    id: String,
    cwd: Option<String>,
    branch: Option<String>,
    updated_ms: i64,
    events_path: PathBuf,
    workspace_path: PathBuf,
}

/// Every session in `session-store.db`. `updated_ms` is the later of the
/// row's `updated_at` and the mtime of its `events.jsonl`: Copilot bumps
/// `updated_at` per user message, while the assistant's events keep landing
/// in the file afterwards.
fn load_db_sessions(conn: &Connection, state_dir: &Path) -> Result<Vec<SessionMeta>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, cwd, branch, updated_at FROM sessions ORDER BY updated_at ASC, id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;

    let mut out = Vec::new();
    for row in rows {
        let (id, cwd, branch, updated_at) = row?;
        let dir = state_dir.join(&id);
        let events_path = dir.join("events.jsonl");
        let updated_ms = updated_at
            .as_deref()
            .and_then(parse_ts_ms)
            .unwrap_or(0)
            .max(mtime_ms(&events_path).unwrap_or(0));
        out.push(SessionMeta {
            id,
            cwd: cwd.filter(|s| !s.is_empty()),
            branch: branch.filter(|s| !s.is_empty() && s != "HEAD"),
            updated_ms,
            events_path,
            workspace_path: dir.join("workspace.yaml"),
        });
    }
    Ok(out)
}

fn scan_state_dir(
    state_dir: &Path,
    cursor: i64,
    seen_ids: &HashSet<String>,
) -> Result<Vec<SessionMeta>> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(state_dir) else {
        return Ok(out);
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(id) = dir.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        if id.starts_with('.') || seen_ids.contains(&id) {
            continue;
        }
        let events_path = dir.join("events.jsonl");
        let Some(updated_ms) = mtime_ms(&events_path) else {
            continue;
        };
        if updated_ms < cursor {
            continue;
        }
        out.push(SessionMeta {
            id,
            cwd: None,
            branch: None,
            updated_ms,
            events_path,
            workspace_path: dir.join("workspace.yaml"),
        });
    }
    Ok(out)
}

/// Modification time in ms since the epoch, if the file exists.
fn mtime_ms(path: &Path) -> Option<i64> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

#[derive(Default)]
struct WorkspaceYaml {
    cwd: Option<String>,
    branch: Option<String>,
}

fn read_workspace_yaml(path: &Path) -> WorkspaceYaml {
    let Ok(content) = std::fs::read_to_string(path) else {
        return WorkspaceYaml::default();
    };
    let mut ws = WorkspaceYaml::default();
    for line in content.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            let val = val
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
                .or_else(|| val.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
                .unwrap_or(val)
                .trim();
            if val.is_empty() {
                continue;
            }
            match key {
                "cwd" => ws.cwd = Some(val.to_string()),
                "branch" => ws.branch = Some(val.to_string()),
                _ => {}
            }
        }
    }
    ws
}

#[derive(Debug, Clone)]
struct UsageRecord {
    model: Option<String>,
    usage: Usage,
    status: Status,
}

fn read_session(meta: &SessionMeta, out: &mut dyn FnMut(Option<&str>, Record)) -> Result<u64> {
    let file = File::open(&meta.events_path)
        .with_context(|| format!("opening {}", meta.events_path.display()))?;
    let reader = BufReader::with_capacity(256 * 1024, file);

    let ws = read_workspace_yaml(&meta.workspace_path);
    let mut session_id = meta.id.clone();
    let mut cwd = meta.cwd.clone().or(ws.cwd);
    let branch = meta.branch.clone().or(ws.branch);

    let mut events: Vec<Value> = Vec::new();
    let mut usage_by_api_call: HashMap<String, UsageRecord> = HashMap::new();
    let mut malformed = 0u64;

    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            malformed += 1;
            continue;
        };
        let event_type = val.get("type").and_then(Value::as_str).unwrap_or("");
        match event_type {
            "session.start" => {
                if let Some(sid) = val.pointer("/data/sessionId").and_then(Value::as_str) {
                    if !sid.is_empty() {
                        session_id = sid.to_string();
                    }
                }
                if cwd.is_none() {
                    cwd = val
                        .pointer("/data/context/cwd")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
            "session.resume" => {
                if cwd.is_none() {
                    cwd = val
                        .pointer("/data/context/cwd")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
            }
            "session.usage_record" => {
                if let Some(u) = val.pointer("/data/usage") {
                    if let Some(api_call_id) = u.get("apiCallId").and_then(Value::as_str) {
                        if !api_call_id.is_empty() {
                            usage_by_api_call
                                .insert(api_call_id.to_string(), parse_usage_record(u));
                        }
                    }
                }
            }
            _ => {}
        }
        events.push(val);
    }

    let project = cwd.as_deref().map(project_name);
    let mut current_model: Option<String> = None;
    let mut tool_meta: HashMap<String, String> = HashMap::new();

    for val in &events {
        let event_type = val.get("type").and_then(Value::as_str).unwrap_or("");
        let data = val.get("data").unwrap_or(&Value::Null);
        let event_id = val.get("id").and_then(Value::as_str).unwrap_or("");
        let ts = val
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_ts);

        match event_type {
            "session.start" | "session.resume" => {
                if let Some(m) = data.get("selectedModel").and_then(Value::as_str) {
                    if let Some(norm) = normalize_model(m) {
                        current_model = Some(norm);
                    }
                }
            }
            "session.auto_mode_resolved" => {
                if let Some(m) = data.get("chosenModel").and_then(Value::as_str) {
                    if let Some(norm) = normalize_model(m) {
                        current_model = Some(norm);
                    }
                }
            }
            "session.model_change" => {
                if let Some(m) = data.get("newModel").and_then(Value::as_str) {
                    if let Some(norm) = normalize_model(m) {
                        current_model = Some(norm);
                    }
                }
            }
            "user.message" => {
                let Some(timestamp) = ts else { continue };
                let text = data
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if text.is_empty() {
                    continue;
                }
                let id = data
                    .get("messageId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(event_id);
                if id.is_empty() {
                    continue;
                }
                out(
                    project.as_deref(),
                    Record::Prompt(Prompt {
                        id: id.to_string(),
                        session_id: session_id.clone(),
                        is_subagent: false,
                        timestamp,
                        text: text.to_string(),
                        branch: branch.clone(),
                    }),
                );
            }
            "assistant.message" => {
                let Some(timestamp) = ts else { continue };
                let msg_id = data
                    .get("messageId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(event_id);
                let api_call_id = data
                    .get("apiCallId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(msg_id);
                let line_id = if !event_id.is_empty() {
                    event_id
                } else {
                    msg_id
                };
                if api_call_id.is_empty() || line_id.is_empty() {
                    continue;
                }

                let usage_rec = usage_by_api_call.get(api_call_id);
                let model = data
                    .get("model")
                    .and_then(Value::as_str)
                    .and_then(normalize_model)
                    .or_else(|| usage_rec.and_then(|u| u.model.clone()))
                    .or_else(|| current_model.clone())
                    .unwrap_or_else(|| "unknown".to_string());

                let mut blocks = Vec::new();
                if let Some(reasoning) = data.get("reasoningText").and_then(Value::as_str) {
                    if !reasoning.trim().is_empty() {
                        blocks.push(TextBlock {
                            kind: TextKind::Thinking,
                            text: reasoning.to_string(),
                        });
                    }
                }
                if let Some(content) = data.get("content").and_then(Value::as_str) {
                    if !content.trim().is_empty() {
                        blocks.push(TextBlock {
                            kind: TextKind::Text,
                            text: content.to_string(),
                        });
                    }
                }

                let mut tool_calls = Vec::new();
                if let Some(reqs) = data.get("toolRequests").and_then(Value::as_array) {
                    for req in reqs {
                        if let Some(tc) = parse_tool_request(req, cwd.as_deref()) {
                            tool_meta.insert(tc.id.clone(), tc.name.clone());
                            tool_calls.push(tc);
                        }
                    }
                }

                let is_subagent = data
                    .get("parentToolCallId")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());

                let (usage, status) = match usage_rec {
                    Some(u) => (u.usage, u.status.clone()),
                    None => (Usage::default(), Status::Ok),
                };

                out(
                    project.as_deref(),
                    Record::Message(Message {
                        id: api_call_id.to_string(),
                        line_id: line_id.to_string(),
                        session_id: session_id.clone(),
                        is_subagent,
                        timestamp,
                        model,
                        status,
                        usage,
                        speed: None,
                        blocks,
                        tool_calls,
                        branch: branch.clone(),
                    }),
                );
            }
            "tool.execution_start" => {
                let Some(call_id) = data.get("toolCallId").and_then(Value::as_str) else {
                    continue;
                };
                if call_id.is_empty() || tool_meta.contains_key(call_id) {
                    continue;
                }
                let raw_name = data.get("toolName").and_then(Value::as_str).unwrap_or("");
                let (canonical, _) = canonical_tool_name(raw_name);
                tool_meta.insert(call_id.to_string(), canonical);
            }
            "tool.execution_complete" => {
                let Some(call_id) = data
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let success = data.get("success").and_then(Value::as_bool).unwrap_or(true);
                let is_error = !success;
                let content = data
                    .pointer("/result/content")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let output = prefix_chars(content, OUTPUT_PREFIX);
                let error_text = if is_error {
                    let err = prefix_chars(content, ERROR_PREFIX);
                    (!err.is_empty()).then_some(err)
                } else {
                    None
                };

                let is_bash = tool_meta.get(call_id).is_some_and(|n| n == "Bash");
                let (commits, prs) = if !is_error && is_bash {
                    (git::parse_output(&output), git::parse_prs(&output))
                } else {
                    (Vec::new(), Vec::new())
                };

                out(
                    project.as_deref(),
                    Record::ToolResult(ToolResult {
                        tool_call_id: call_id.to_string(),
                        is_error,
                        error_text,
                        timestamp: ts,
                        commits,
                        prs,
                    }),
                );
            }
            "session.error" => {
                let Some(timestamp) = ts else { continue };
                if event_id.is_empty() {
                    continue;
                }
                let status_code = data.get("statusCode").and_then(Value::as_u64);
                let err_kind = match status_code {
                    Some(429) => "rate_limit",
                    Some(529) => "overloaded",
                    _ => "api_error",
                };
                let model = current_model.as_deref().unwrap_or("unknown").to_string();
                out(
                    project.as_deref(),
                    Record::Message(Message {
                        id: event_id.to_string(),
                        line_id: event_id.to_string(),
                        session_id: session_id.clone(),
                        is_subagent: false,
                        timestamp,
                        model,
                        status: Status::Error(err_kind.to_string()),
                        usage: Usage::default(),
                        speed: None,
                        blocks: Vec::new(),
                        tool_calls: Vec::new(),
                        branch: branch.clone(),
                    }),
                );
            }
            _ => {}
        }
    }

    Ok(malformed)
}

fn parse_usage_record(u: &Value) -> UsageRecord {
    let model = u
        .get("model")
        .or_else(|| u.get("responseModel"))
        .and_then(Value::as_str)
        .and_then(normalize_model);

    let raw_input = u.get("inputTokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = u
        .get("cacheReadTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_write = u
        .get("cacheWriteTokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    // Copilot's `inputTokens` includes `cacheReadTokens` + `cacheWriteTokens`;
    // subtract them so `usage.input` counts only uncached input tokens.
    let input = raw_input.saturating_sub(cache_read.saturating_add(cache_write));
    let output = u.get("outputTokens").and_then(Value::as_u64).unwrap_or(0);

    UsageRecord {
        model,
        usage: Usage {
            input,
            cache_write,
            cache_read,
            output,
            cache_write_5m: None,
            cache_write_1h: None,
        },
        status: Status::Ok,
    }
}

fn parse_tool_request(req: &Value, cwd: Option<&str>) -> Option<ToolCall> {
    let id = req
        .get("toolCallId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let raw_name = req
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("other");
    let (name, _) = canonical_tool_name(raw_name);
    let args = req.get("arguments").unwrap_or(&Value::Null);
    let summary = tool_summary(&name, args, req);
    let git_dirs = if name == "Bash" {
        args.get("command")
            .and_then(Value::as_str)
            .map(|cmd| git::commit_dirs(cmd, cwd))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    Some(ToolCall {
        id,
        name,
        full_name: raw_name.to_string(),
        summary,
        git_dirs,
    })
}

fn canonical_tool_name(raw: &str) -> (String, bool) {
    match raw {
        "bash" | "run_in_terminal" | "shell" | "exec" => ("Bash".to_string(), false),
        "view" | "read_file" | "read" => ("Read".to_string(), false),
        "edit" | "replace_string_in_file" | "insert_edit_into_file" => ("Edit".to_string(), false),
        "create" | "create_file" | "write_file" | "write" => ("Write".to_string(), false),
        "multi_edit" => ("MultiEdit".to_string(), false),
        "grep" | "grep_search" | "ripgrep" => ("Grep".to_string(), false),
        "glob" | "find_files" | "file_search" => ("Glob".to_string(), false),
        "web_fetch" | "fetch_webpage" => ("WebFetch".to_string(), false),
        "web_search" => ("WebSearch".to_string(), false),
        "task" | "agent" | "run_subagent" => ("Agent".to_string(), false),
        "ask_user" => ("AskUserQuestion".to_string(), false),
        "skill" => ("Skill".to_string(), false),
        "todo" | "manage_todo_list" | "update_todo_list" => ("TodoWrite".to_string(), false),
        other if other.contains("__") || other.starts_with("mcp_") || other.contains('/') => {
            ("mcp".to_string(), true)
        }
        other => (other.to_string(), false),
    }
}

fn tool_summary(canonical: &str, args: &Value, req: &Value) -> String {
    let str_arg = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    };
    match canonical {
        "Bash" => {
            let cmd = str_arg("command").unwrap_or("");
            match str_arg("description") {
                Some(desc) if !cmd.is_empty() => format!("{desc}: {cmd}"),
                _ => cmd.to_string(),
            }
        }
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "Read" => str_arg("path")
            .or_else(|| str_arg("filePath"))
            .or_else(|| str_arg("file_path"))
            .unwrap_or("")
            .to_string(),
        "Grep" | "Glob" => {
            let pat = str_arg("pattern")
                .or_else(|| str_arg("query"))
                .unwrap_or("");
            match str_arg("path").or_else(|| str_arg("directory")) {
                Some(p) if !pat.is_empty() => format!("{pat}: {p}"),
                Some(p) => p.to_string(),
                None => pat.to_string(),
            }
        }
        "WebFetch" => str_arg("url").unwrap_or("").to_string(),
        "WebSearch" => str_arg("query").unwrap_or("").to_string(),
        _ => req
            .get("intentionSummary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

fn normalize_model(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "auto" {
        return None;
    }
    let model = trimmed.rsplit('/').next().unwrap_or(trimmed);
    (!model.is_empty()).then(|| model.to_string())
}

/// Claude-Code-style project name: every character outside `[A-Za-z0-9-]` -> `-`.
fn project_name(cwd: &str) -> String {
    if cwd.is_empty() {
        return "-".to_string();
    }
    cwd.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// RFC 3339, or SQLite's `datetime('now')` form (`YYYY-MM-DD HH:MM:SS`, UTC),
/// which is the column default in `session-store.db`.
fn parse_ts_ms(s: &str) -> Option<i64> {
    parse_ts(s)
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M:%S%.f")
                .ok()
                .map(|dt| dt.and_utc())
        })
        .map(|dt| dt.timestamp_millis())
}

fn prefix_chars(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clioilc_core::contract;
    use std::io::Write;

    #[test]
    fn reader_has_valid_name_and_extensions() {
        let r = CopilotReader;
        assert_eq!(r.name(), "copilot");
        assert!(contract::is_label(r.name()));
        assert!(r.is_tracked(Path::new("session-state/uuid/events.jsonl")));
        assert!(!r.is_tracked(Path::new("session-state/uuid/workspace.yaml")));
    }

    #[test]
    fn records_follow_the_contract() {
        let dir = std::env::temp_dir().join(format!(
            "clioilc-copilot-test-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let sess_dir = dir.join("session-state").join("sess-123");
        std::fs::create_dir_all(&sess_dir).unwrap();

        let events = [
            r#"{"type":"session.start","data":{"sessionId":"sess-123","selectedModel":"auto","context":{"cwd":"/Users/me/app"}},"id":"e1","timestamp":"2026-12-04T16:58:11.344Z"}"#,
            r#"{"type":"session.auto_mode_resolved","data":{"chosenModel":"gpt-6-luna"},"id":"e2","timestamp":"2026-12-04T16:58:13.184Z"}"#,
            r#"{"type":"user.message","data":{"content":"fix the permissions","transformedContent":"<current_datetime>now</current_datetime>\n\nfix the permissions","messageId":"m-user-1"},"id":"e3","timestamp":"2026-12-04T16:58:17.934Z"}"#,
            r#"{"type":"hook.start","data":{"hookType":"sessionStart"},"id":"e4","timestamp":"2026-12-04T16:58:18.000Z"}"#,
            r#"{"type":"session.usage_record","data":{"usage":{"model":"gpt-6-luna","inputTokens":26199,"outputTokens":216,"cacheReadTokens":0,"cacheWriteTokens":26196,"apiCallId":"call-1"}},"id":"e5","timestamp":"2026-12-04T16:58:25.121Z"}"#,
            r#"{"type":"assistant.message","data":{"messageId":"m-asst-1","apiCallId":"call-1","model":"gpt-6-luna","content":"Checking file","reasoningText":"Let me check","toolRequests":[{"toolCallId":"tc-1","name":"view","arguments":{"path":"/Users/me/app/main.rs"}},{"toolCallId":"tc-2","name":"bash","arguments":{"command":"ls -la","description":"List files"}}]},"id":"e6","timestamp":"2026-12-04T16:58:25.131Z"}"#,
            r#"{"type":"tool.execution_complete","data":{"toolCallId":"tc-2","success":false,"result":{"content":"ls: cannot access: Permission denied"}},"id":"e7","timestamp":"2026-12-04T16:58:26.000Z"}"#,
        ];

        let events_path = sess_dir.join("events.jsonl");
        let mut f = File::create(&events_path).unwrap();
        for line in &events {
            writeln!(f, "{line}").unwrap();
        }
        std::fs::write(
            sess_dir.join("workspace.yaml"),
            "id: sess-123\ncwd: /Users/me/app\nbranch: main\n",
        )
        .unwrap();

        let mut collected: Vec<(Option<String>, Record)> = Vec::new();
        let db_path = dir.join("session-store.db");
        CopilotReader
            .read_since(&db_path, 0, &mut |proj, rec| {
                collected.push((proj.map(str::to_string), rec));
            })
            .unwrap();

        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(collected.len(), 3);
        for (proj, rec) in &collected {
            assert_eq!(proj.as_deref(), Some("-Users-me-app"));
            contract::assert_conforms("copilot", proj.as_deref(), std::slice::from_ref(rec));
        }

        // Verify uncached input token subtraction: 26199 - 26196 = 3
        match &collected[1].1 {
            Record::Message(m) => {
                assert_eq!(m.id, "call-1");
                assert_eq!(m.usage.input, 3);
                assert_eq!(m.usage.cache_write, 26196);
                assert_eq!(m.usage.output, 216);
                assert_eq!(m.tool_calls[0].name, "Read");
                assert_eq!(m.tool_calls[1].name, "Bash");
                assert_eq!(m.branch.as_deref(), Some("main"));
            }
            other => panic!("expected Message, got {other:?}"),
        }

        assert_eq!(
            normalize_model("deepseek/deepseek-flash").as_deref(),
            Some("deepseek-flash")
        );
        assert_eq!(normalize_model("auto"), None);
    }

    fn temp_home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clioilc-copilot-{tag}-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(dir.join("session-state")).unwrap();
        dir
    }

    fn write_events(home: &Path, id: &str, lines: &[String]) {
        let dir = home.join("session-state").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("events.jsonl"))
            .unwrap();
        for line in lines {
            writeln!(f, "{line}").unwrap();
        }
    }

    fn user_msg(id: &str, ts: &str, text: &str) -> String {
        format!(
            r#"{{"type":"user.message","data":{{"content":"{text}","messageId":"{id}"}},"id":"ev-{id}","timestamp":"{ts}"}}"#
        )
    }

    fn create_store(home: &Path, rows: &[(&str, &str)]) -> PathBuf {
        let db = home.join("session-store.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (id TEXT PRIMARY KEY, cwd TEXT, repository TEXT,
             host_type TEXT, branch TEXT, summary TEXT,
             created_at TEXT DEFAULT (datetime('now')), updated_at TEXT DEFAULT (datetime('now')));",
        )
        .unwrap();
        for (id, updated) in rows {
            conn.execute(
                "INSERT INTO sessions (id, cwd, updated_at) VALUES (?1, '/w/app', ?2)",
                [id, updated],
            )
            .unwrap();
        }
        db
    }

    /// Prompt ids read after `cursor`, each tagged with its project.
    fn prompt_ids(db: &Path, cursor: i64) -> (Vec<String>, i64) {
        let mut ids = Vec::new();
        let next = CopilotReader
            .read_since(db, cursor, &mut |proj, r| {
                if let Record::Prompt(p) = r {
                    ids.push(format!("{}@{}", p.id, proj.unwrap_or("?")));
                }
            })
            .unwrap();
        (ids, next)
    }

    /// `sessions.updated_at` lags `events.jsonl` (it is bumped per user
    /// message). Events written to an older session after a newer session
    /// moved the cursor must still be read.
    #[test]
    fn late_events_in_an_older_session_are_not_lost() {
        let home = temp_home("late");
        write_events(
            &home,
            "sess-a",
            &[user_msg("a1", "2026-12-04T10:00:00Z", "first")],
        );
        write_events(
            &home,
            "sess-b",
            &[user_msg("b1", "2026-12-04T10:05:00Z", "second")],
        );
        let db = create_store(
            &home,
            &[
                ("sess-a", "2026-12-04T10:00:00.000Z"),
                ("sess-b", "2026-12-04T10:05:00.000Z"),
            ],
        );

        let (ids, cursor) = prompt_ids(&db, 0);
        assert_eq!(ids, ["a1@-w-app", "b1@-w-app"]);

        // Session A keeps writing; its row in session-store.db is unchanged.
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_events(
            &home,
            "sess-a",
            &[user_msg("a2", "2026-12-04T10:06:00Z", "later")],
        );

        let (ids, next) = prompt_ids(&db, cursor);
        std::fs::remove_dir_all(&home).unwrap();
        // Re-read with its DB metadata, so the project stays the same.
        // (B may be re-read too: the cursor is inclusive, inserts are upserts.)
        let a: Vec<_> = ids.iter().filter(|i| i.starts_with('a')).collect();
        assert_eq!(a, ["a1@-w-app", "a2@-w-app"]);
        assert!(next >= cursor);
    }

    #[test]
    fn sqlite_default_timestamp_format_is_parsed() {
        assert_eq!(
            parse_ts_ms("2026-12-04 16:58:06"),
            parse_ts_ms("2026-12-04T16:58:06Z")
        );
        assert!(parse_ts_ms("2026-12-04 16:58:06").is_some());
    }

    #[test]
    fn assistant_lines_sharing_an_api_call_share_one_message_id() {
        let home = temp_home("shared");
        let lines = [
            r#"{"type":"session.start","data":{"sessionId":"s1","selectedModel":"copilot/claude-x","context":{"cwd":"/w/app"}},"id":"e1","timestamp":"2026-12-04T10:00:00Z"}"#,
            r#"{"type":"user.message","data":{"content":"hi","messageId":"u1"},"id":"e2","timestamp":"2026-12-04T10:00:01Z"}"#,
            r#"{"type":"assistant.message","data":{"messageId":"m1","apiCallId":"api-1","content":"","reasoningText":"think"},"id":"e3","timestamp":"2026-12-04T10:00:02Z"}"#,
            r#"{"type":"assistant.message","data":{"messageId":"m2","apiCallId":"api-1","content":"answer"},"id":"e4","timestamp":"2026-12-04T10:00:03Z"}"#,
            r#"{"type":"session.usage_record","data":{"usage":{"inputTokens":100,"outputTokens":7,"cacheReadTokens":60,"cacheWriteTokens":10,"apiCallId":"api-1"}},"id":"e5","timestamp":"2026-12-04T10:00:04Z"}"#,
            r#"{"type":"session.error","data":{"statusCode":429,"message":"slow down"},"id":"e6","timestamp":"2026-12-04T10:00:05Z"}"#,
        ];
        write_events(&home, "s1", &lines.map(String::from));

        // No session-store.db: discovered by scanning session-state/.
        let mut msgs = Vec::new();
        CopilotReader
            .read_since(&home.join("session-store.db"), 0, &mut |proj, r| {
                contract::assert_conforms("copilot", proj, std::slice::from_ref(&r));
                if let Record::Message(m) = r {
                    msgs.push(m);
                }
            })
            .unwrap();
        std::fs::remove_dir_all(&home).unwrap();

        assert_eq!(msgs.len(), 3);
        // Usage recorded after the messages is still attached to both lines.
        for m in &msgs[..2] {
            assert_eq!(m.id, "api-1");
            assert_eq!(m.model, "claude-x");
            assert_eq!(
                (
                    m.usage.input,
                    m.usage.cache_read,
                    m.usage.cache_write,
                    m.usage.output
                ),
                (30, 60, 10, 7)
            );
        }
        assert_ne!(msgs[0].line_id, msgs[1].line_id);
        assert_eq!(msgs[0].blocks[0].kind, TextKind::Thinking);
        assert_eq!(msgs[2].status, Status::Error("rate_limit".into()));
        assert_eq!(msgs[2].model, "claude-x");
    }
}
