//! Reader for opencode (sst/opencode, CLI and desktop app), which keeps its
//! history in a SQLite database: `~/.local/share/opencode/opencode.db`
//! (`$XDG_DATA_HOME/opencode` when set). `log/opencode.log` next to it only
//! holds server diagnostics, no conversation or usage.
//!
//! The database belongs to opencode: it is opened read-only. Tables used:
//!
//! - `session_v2`: one row per conversation, with its folder (`directory`)
//!   and `parent_id` for subagent sessions (the `task` tool).
//! - `session_message`: one row per message, `type` + JSON `data`:
//!   - `user`: what the human typed (`data.text`);
//!   - `assistant`: one model response with `data.model.id` and
//!     `data.tokens` `{input, output, reasoning, cache: {read, write}}`.
//!     `input` already excludes the cache; `output` excludes `reasoning`,
//!     so the two are added (the contract counts thinking as output);
//!   - `compaction` (status `completed`): a summary call, with tokens;
//!   - `idle`, `shell` (a `!command` the human ran), `synthetic`, ...:
//!     no usage.
//! - `session_part`: the content of an assistant message, by `ordinal`:
//!   `text`, `reasoning`, and `tool` `{id, name, state: {status, input,
//!   content, error, metadata}, time}`. A shell call's exit code is
//!   `state.metadata.exit`.
//!
//! Rows are updated in place while a response streams (tokens and tool
//! states arrive at the end), so the cursor is `time_updated` in
//! milliseconds, not a row id, and an assistant message is only read once
//! it is complete. Rows at the cursor's millisecond are read again on the
//! next call so that none written in that same millisecond is missed;
//! `UsageDb` dedupes them by id.
//!
//! Not covered: the tokens of opencode's title generation, which it only
//! adds to the session totals (`session_v2.tokens_*`) without a message.

use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use clioilc_core::git;
use clioilc_core::reader::DatabaseSource;
use clioilc_core::usage::{
    Message, Prompt, Record, Status, TextBlock, TextKind, ToolCall, ToolResult, Usage,
};
use clioilc_core::{home_dir, Reader};
use regex::Regex;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Tool output kept to look for commits, PR URLs and the error text.
const OUTPUT_PREFIX: usize = 16 * 1024;

#[derive(Debug, Default, Clone, Copy)]
pub struct OpencodeReader;

impl Reader for OpencodeReader {
    fn name(&self) -> &'static str {
        "opencode"
    }

    fn default_watch_dir(&self) -> Result<PathBuf> {
        let data = match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => home_dir()?.join(".local/share"),
        };
        Ok(data.join("opencode"))
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["db"]
    }

    fn database(&self) -> Option<&dyn DatabaseSource> {
        Some(self)
    }
}

impl DatabaseSource for OpencodeReader {
    fn path(&self) -> Result<PathBuf> {
        Ok(self.default_watch_dir()?.join("opencode.db"))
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

        let rows = read_rows(&conn, cursor)?;
        let mut sessions: HashMap<String, Option<Session>> = HashMap::new();
        // Messages in a shape this reader does not know (opencode changed
        // its format) are reported, so they are not lost silently.
        let mut unreadable = 0u64;
        let mut next = cursor;
        for row in &rows {
            next = next.max(row.time_updated);
            if !sessions.contains_key(&row.session_id) {
                let s = session(&conn, &row.session_id)?;
                sessions.insert(row.session_id.clone(), s);
            }
            let Some(Some(s)) = sessions.get(&row.session_id) else {
                continue;
            };
            let Ok(data) = serde_json::from_str::<Value>(&row.data) else {
                unreadable += 1;
                continue;
            };
            if !data.is_object() || !KNOWN_TYPES.contains(&row.kind.as_str()) {
                unreadable += 1;
                continue;
            }
            let parts = if row.kind == "assistant" && is_complete(&data) {
                read_parts(&conn, &row.id)?
            } else {
                Vec::new()
            };
            let project = project_name(&s.directory);
            for record in records(row, &data, &parts, s) {
                out(Some(&project), record);
            }
        }
        if unreadable > 0 {
            eprintln!(
                "[opencode] {unreadable} message(s) in an unknown format were skipped; clioilc may need an update"
            );
        }
        Ok(next)
    }
}

/// Message types of opencode 2.x (`Session.Message.Info`).
const KNOWN_TYPES: &[&str] = &[
    "user",
    "assistant",
    "compaction",
    "idle",
    "shell",
    "synthetic",
    "system",
    "skill",
    "agent-switched",
    "model-switched",
    "location-switched",
];

/// The line opencode puts before a subagent's instructions.
const SUBAGENT_PREAMBLE: &str = "You are a subagent spawned by another session.";

struct Row {
    id: String,
    session_id: String,
    kind: String,
    time_created: i64,
    time_updated: i64,
    data: String,
}

struct Session {
    directory: String,
    /// The top-level session: subagents report under their parent's id.
    root_id: String,
    is_subagent: bool,
}

fn read_rows(conn: &Connection, cursor: i64) -> Result<Vec<Row>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, session_id, type, time_created, time_updated, data
         FROM session_message
         WHERE time_updated >= ?1
         ORDER BY time_updated, id",
    )?;
    let rows = stmt.query_map([cursor], |r| {
        Ok(Row {
            id: r.get(0)?,
            session_id: r.get(1)?,
            kind: r.get(2)?,
            time_created: r.get(3)?,
            time_updated: r.get(4)?,
            data: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The parts of one message, in order, as parsed JSON.
fn read_parts(conn: &Connection, message_id: &str) -> Result<Vec<Value>> {
    let mut stmt = conn.prepare_cached(
        "SELECT call_id, data FROM session_part WHERE message_id = ?1 ORDER BY ordinal",
    )?;
    let rows = stmt.query_map([message_id], |r| {
        Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut parts = Vec::new();
    for row in rows {
        let (call_id, data) = row?;
        let Ok(mut part) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        // The call id is in the JSON too; the column is the fallback.
        if let (Some(id), Value::Object(map)) = (call_id, &mut part) {
            map.entry("id").or_insert(Value::String(id));
        }
        parts.push(part);
    }
    Ok(parts)
}

fn session(conn: &Connection, id: &str) -> Result<Option<Session>> {
    let row = |id: &str| -> Result<Option<(String, Option<String>)>> {
        Ok(conn
            .query_row(
                "SELECT directory, parent_id FROM session_v2 WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    };
    let Some((directory, mut parent)) = row(id)? else {
        return Ok(None);
    };
    let mut root_id = id.to_string();
    // Nested subagents: walk up to the top-level session (bounded, in case
    // of a cycle).
    for _ in 0..32 {
        let Some(p) = parent.filter(|p| !p.is_empty()) else {
            break;
        };
        root_id = p.clone();
        parent = row(&p)?.and_then(|(_, pp)| pp);
    }
    Ok(Some(Session {
        directory,
        is_subagent: root_id != id,
        root_id,
    }))
}

/// The project name Claude Code gives a folder (`/Users/me/app` ->
/// `-Users-me-app`), so work on the same folder with either agent is one
/// project.
pub fn project_name(dir: &str) -> String {
    dir.trim_end_matches('/')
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

/// A response that is done streaming: its tokens and tool states are final.
fn is_complete(data: &Value) -> bool {
    !data["time"]["completed"].is_null() || !data["error"].is_null()
}

fn millis(ms: Option<i64>) -> Option<DateTime<Utc>> {
    ms.and_then(|ms| Utc.timestamp_millis_opt(ms).single())
}

fn records(row: &Row, data: &Value, parts: &[Value], s: &Session) -> Vec<Record> {
    let timestamp = millis(data["time"]["created"].as_i64())
        .or_else(|| millis(Some(row.time_created)))
        .unwrap_or_else(Utc::now);
    match row.kind.as_str() {
        "user" => {
            let text = data["text"]
                .as_str()
                .or_else(|| data["metadata"]["displayText"].as_str())
                .unwrap_or_default()
                .trim();
            // opencode prefixes the instructions it hands a subagent.
            let text = text
                .strip_prefix(SUBAGENT_PREAMBLE)
                .map_or(text, str::trim_start);
            if text.is_empty() {
                return Vec::new();
            }
            vec![Record::Prompt(Prompt {
                id: row.id.clone(),
                session_id: s.root_id.clone(),
                is_subagent: s.is_subagent,
                timestamp,
                text: text.to_string(),
                branch: None,
            })]
        }
        "assistant" if is_complete(data) => assistant(row, data, parts, s, timestamp),
        "compaction" if data["status"] == "completed" || data["status"] == "failed" => {
            let usage = usage(&data["tokens"]);
            if usage == Usage::default() {
                return Vec::new();
            }
            vec![Record::Message(Message {
                id: row.id.clone(),
                line_id: row.id.clone(),
                session_id: s.root_id.clone(),
                is_subagent: s.is_subagent,
                timestamp,
                model: model_id(&data["model"]),
                status: status(&data["error"]),
                usage,
                speed: None,
                blocks: Vec::new(),
                tool_calls: Vec::new(),
                branch: None,
            })]
        }
        _ => Vec::new(),
    }
}

fn assistant(
    row: &Row,
    data: &Value,
    parts: &[Value],
    s: &Session,
    timestamp: DateTime<Utc>,
) -> Vec<Record> {
    let mut blocks = Vec::new();
    let mut tool_calls = Vec::new();
    let mut results = Vec::new();
    for part in parts {
        match part["type"].as_str() {
            Some(kind @ ("text" | "reasoning")) => {
                let text = part["text"].as_str().unwrap_or_default();
                if !text.trim().is_empty() {
                    blocks.push(TextBlock {
                        kind: if kind == "text" {
                            TextKind::Text
                        } else {
                            TextKind::Thinking
                        },
                        text: text.to_string(),
                    });
                }
            }
            Some("tool") => {
                let calls = tool_calls_of(part, &s.directory);
                if let Some(result) = tool_result(part) {
                    // A patch over several files is one call per file:
                    // each gets the call's result.
                    for c in &calls {
                        results.push(Record::ToolResult(ToolResult {
                            tool_call_id: c.id.clone(),
                            ..result.clone()
                        }));
                    }
                }
                tool_calls.extend(calls);
            }
            _ => {}
        }
    }
    let mut out = vec![Record::Message(Message {
        id: row.id.clone(),
        line_id: row.id.clone(),
        session_id: s.root_id.clone(),
        is_subagent: s.is_subagent,
        timestamp,
        model: model_id(&data["model"]),
        status: status(&data["error"]),
        usage: usage(&data["tokens"]),
        speed: None,
        blocks,
        tool_calls,
        branch: None,
    })];
    out.extend(results);
    out
}

fn usage(t: &Value) -> Usage {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    Usage {
        input: n(&t["input"]),
        cache_write: n(&t["cache"]["write"]),
        cache_read: n(&t["cache"]["read"]),
        // opencode counts reasoning apart; the contract counts it as output.
        output: n(&t["output"]) + n(&t["reasoning"]),
        cache_write_5m: None,
        cache_write_1h: None,
    }
}

/// `{"id": "claude-sonnet-4-5", "providerID": "anthropic"}` -> the id.
/// Routed ids such as `anthropic/claude-sonnet-4.5` (OpenRouter) are not
/// labels: their last segment is the provider's own model id.
fn model_id(model: &Value) -> String {
    let id = match model {
        Value::String(s) => s.as_str(),
        _ => model["id"]
            .as_str()
            .or_else(|| model["modelID"].as_str())
            .unwrap_or_default(),
    }
    .trim();
    if id.is_empty() {
        return "unknown".into();
    }
    match id.rsplit_once('/') {
        Some((_, last)) if !clioilc_core::contract::is_label(id) && !last.is_empty() => {
            last.to_string()
        }
        _ => id.to_string(),
    }
}

/// `Session.StructuredError` `{type, message, status?}` -> an error kind.
fn status(error: &Value) -> Status {
    if error.is_null() {
        return Status::Ok;
    }
    let kind = match error["status"].as_u64() {
        Some(429) => "rate_limit".to_string(),
        Some(529) => "overloaded".to_string(),
        _ => snake_case(error["type"].as_str().unwrap_or_default()),
    };
    Status::Error(if kind.is_empty() {
        "api_error".into()
    } else {
        kind
    })
}

/// `ProviderAuthError` -> `provider_auth_error`, `APIError` -> `api_error`.
fn snake_case(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() {
            let prev_lower =
                i > 0 && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit());
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            let prev_upper = i > 0 && chars[i - 1].is_ascii_uppercase();
            if prev_lower || (prev_upper && next_lower) {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('_') && !out.is_empty() {
            out.push('_');
        }
    }
    out.trim_end_matches('_').to_string()
}

/// A tool call's input object (`state.input`); while streaming it is still
/// a JSON string.
fn input_of(part: &Value) -> Value {
    match &part["state"]["input"] {
        Value::String(s) => serde_json::from_str(s).unwrap_or_default(),
        v => v.clone(),
    }
}

fn tool_calls_of(part: &Value, cwd: &str) -> Vec<ToolCall> {
    let Some(id) = part["id"].as_str().filter(|i| !i.is_empty()) else {
        return Vec::new();
    };
    let full_name = part["name"].as_str().unwrap_or_default();
    let args = input_of(part);
    let s = |k: &str| args[k].as_str().map(str::trim).filter(|v| !v.is_empty());
    let path = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| s(k))
            .map(|p| absolute(p, cwd))
            .unwrap_or_default()
    };
    let with_path = |head: Option<&str>| {
        let head = head.unwrap_or_default();
        match s("path") {
            Some(p) if !head.is_empty() => format!("{head}: {p}"),
            Some(p) => p.to_string(),
            None => head.to_string(),
        }
    };
    let call = |name: &str, summary: String, git_dirs: Vec<String>| ToolCall {
        id: id.to_string(),
        name: name.to_string(),
        full_name: full_name.to_string(),
        summary,
        git_dirs,
    };

    let lower = full_name.to_ascii_lowercase();
    match lower.as_str() {
        "bash" | "shell" => {
            let command = s("command").unwrap_or_default().to_string();
            let workdir = s("workdir").or_else(|| s("cwd")).map(|d| absolute(d, cwd));
            let git_dirs = git::commit_dirs(&command, Some(workdir.as_deref().unwrap_or(cwd)));
            vec![call("Bash", command, git_dirs)]
        }
        "edit" => vec![call(
            "Edit",
            path(&["filePath", "file_path", "path"]),
            vec![],
        )],
        "multiedit" => vec![call(
            "MultiEdit",
            path(&["filePath", "file_path", "path"]),
            vec![],
        )],
        "write" => vec![call(
            "Write",
            path(&["filePath", "file_path", "path"]),
            vec![],
        )],
        "read" => vec![call(
            "Read",
            path(&["filePath", "file_path", "path"]),
            vec![],
        )],
        "apply_patch" | "patch" => {
            let files = patch_files(s("patchText").or_else(|| s("patch")).unwrap_or_default());
            if files.is_empty() {
                return vec![call("Edit", String::new(), vec![])];
            }
            files
                .into_iter()
                .enumerate()
                .map(|(i, (name, file))| ToolCall {
                    // The first file keeps the call id, so its result matches.
                    id: if i == 0 {
                        id.to_string()
                    } else {
                        format!("{id}#{i}")
                    },
                    ..call(name, absolute(&file, cwd), vec![])
                })
                .collect()
        }
        "glob" => vec![call("Glob", with_path(s("pattern")), vec![])],
        "list" | "ls" => vec![call("Glob", with_path(None), vec![])],
        "grep" => vec![call("Grep", with_path(s("pattern")), vec![])],
        "webfetch" => vec![call(
            "WebFetch",
            s("url").unwrap_or_default().into(),
            vec![],
        )],
        "websearch" | "codesearch" => {
            vec![call(
                "WebSearch",
                s("query").unwrap_or_default().into(),
                vec![],
            )]
        }
        "todowrite" => {
            let first = args["todos"][0]["content"].as_str().unwrap_or_default();
            vec![call("TodoWrite", first.trim().into(), vec![])]
        }
        "question" => {
            let qs = args["questions"]
                .as_array()
                .map(|qs| {
                    qs.iter()
                        .filter_map(|q| q["question"].as_str())
                        .collect::<Vec<_>>()
                        .join(" | ")
                })
                .unwrap_or_default();
            vec![call("AskUserQuestion", qs, vec![])]
        }
        "skill" => vec![call(
            "Skill",
            s("name").or_else(|| s("skill")).unwrap_or_default().into(),
            vec![],
        )],
        "task" | "subagent" => {
            let summary = match (s("agent").or_else(|| s("subagent_type")), s("description")) {
                (Some(t), Some(d)) => format!("{t}: {d}"),
                (a, b) => a.or(b).unwrap_or_default().to_string(),
            };
            vec![call("Agent", summary, vec![])]
        }
        // Code mode: a script calling `tools.<namespace>.<tool>(...)`. The
        // tools it called are in `state.metadata.toolCalls`.
        "execute" => {
            let mut names: Vec<&str> = Vec::new();
            for c in part["state"]["metadata"]["toolCalls"]
                .as_array()
                .into_iter()
                .flatten()
            {
                if let Some(t) = c["tool"].as_str() {
                    if !names.contains(&t) {
                        names.push(t);
                    }
                }
            }
            vec![call("execute", names.join(", "), vec![])]
        }
        _ if is_mcp_name(&lower) => vec![call("mcp", summarize(&args), vec![])],
        _ => vec![call(full_name, summarize(&args), vec![])],
    }
}

/// MCP tools are `<server>_<tool>` in opencode; the server name can reveal
/// a private integration. Built-in tools are single words (`apply_patch`
/// is handled before this).
fn is_mcp_name(name: &str) -> bool {
    name.starts_with("mcp") || name.contains('_') || name.contains('.')
}

/// One or two short string arguments describing the call.
fn summarize(args: &Value) -> String {
    let Value::Object(map) = args else {
        return String::new();
    };
    map.values()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= 200 && !v.contains('\n'))
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

fn absolute(path: &str, cwd: &str) -> String {
    if Path::new(path).is_absolute() || cwd.is_empty() {
        path.to_string()
    } else {
        Path::new(cwd).join(path).to_string_lossy().into_owned()
    }
}

/// Files named in an `apply_patch` patch: (`Edit` | `Write`, path).
fn patch_files(patch: &str) -> Vec<(&'static str, String)> {
    static FILE: OnceLock<Regex> = OnceLock::new();
    let re = FILE.get_or_init(|| {
        Regex::new(r"\*\*\* (Add|Update|Delete) File: ([^\n\r]+)").expect("valid regex")
    });
    let mut out: Vec<(&'static str, String)> = Vec::new();
    for c in re.captures_iter(patch) {
        let path = c[2].trim().to_string();
        if path.is_empty() || out.iter().any(|(_, p)| *p == path) {
            continue;
        }
        out.push((if &c[1] == "Add" { "Write" } else { "Edit" }, path));
    }
    out
}

/// The result of a finished tool call; `None` while it still runs.
fn tool_result(part: &Value) -> Option<ToolResult> {
    let state = &part["state"];
    let status = state["status"].as_str()?;
    if status != "completed" && status != "error" {
        return None;
    }
    let tool_call_id = part["id"].as_str().filter(|i| !i.is_empty())?.to_string();
    let exit = state["metadata"]["exit"].as_i64();
    let is_error = status == "error" || exit.is_some_and(|c| c != 0);
    let mut output: String = state["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    if output.len() > OUTPUT_PREFIX {
        output = output.chars().take(OUTPUT_PREFIX).collect();
    }
    let is_shell = matches!(
        part["name"]
            .as_str()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("bash" | "shell")
    );
    let (commits, prs) = if is_error || !is_shell {
        (Vec::new(), Vec::new())
    } else {
        (git::parse_output(&output), git::parse_prs(&output))
    };
    let error_text = is_error
        .then(|| {
            let message = state["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .trim();
            match (message.is_empty(), output.trim().is_empty()) {
                (false, false) => format!("{message}\n{output}"),
                (false, true) => message.to_string(),
                _ => output.clone(),
            }
        })
        .filter(|t| !t.trim().is_empty());
    Some(ToolResult {
        tool_call_id,
        is_error,
        error_text,
        timestamp: millis(part["time"]["completed"].as_i64()),
        commits,
        prs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn session() -> Session {
        Session {
            directory: "/Users/me/src/pay".into(),
            root_id: "ses_root".into(),
            is_subagent: false,
        }
    }

    fn row(id: &str, kind: &str, data: &Value) -> Row {
        Row {
            id: id.into(),
            session_id: "ses_root".into(),
            kind: kind.into(),
            time_created: 1_796_121_933_765,
            time_updated: 1_796_121_935_880,
            data: data.to_string(),
        }
    }

    fn parse(id: &str, kind: &str, data: Value, parts: &[Value]) -> Vec<Record> {
        let out = records(&row(id, kind, &data), &data, parts, &session());
        // What the reader yields must follow the reader contract (docs/readers.md).
        clioilc_core::contract::assert_conforms("opencode", Some("-Users-me-src-pay"), &out);
        out
    }

    /// Rows copied from a real opencode 2.4.3 database.
    const USER: &str = r#"{"metadata":{"displayText":"write JS function for sum","comments":[],"attachments":[],"agent":"build","model":{"modelID":"nemotron-3.5-super-vl-free","providerID":"opencode"}},"time":{"created":1796121950943},"text":"write JS function for sum","files":[],"agents":[]}"#;
    const ASSISTANT: &str = r#"{"time":{"created":1796121950956,"firstToken":1796121956451,"streamed":1796121958157,"completed":1796121958158},"agent":"build","model":{"id":"nemotron-3.5-super-vl-free","providerID":"opencode","variant":"default"},"content":[],"finish":"stop","rawFinish":"stop","cost":0,"tokens":{"input":1140,"output":181,"reasoning":48,"cache":{"read":8672,"write":0}}}"#;
    const REASONING: &str = r#"{"type":"reasoning","text":"The user wants a JavaScript function for sum.","native":{"reasoningField":"reasoning_content"},"time":{"created":1796121956452,"completed":1796121958151}}"#;
    const TEXT: &str = r#"{"type":"text","text":"Here are a couple of options:"}"#;
    const IDLE: &str = r#"{"time":{"created":1796121935886},"outcome":"succeeded"}"#;

    fn v(s: &str) -> Value {
        serde_json::from_str(s).unwrap()
    }

    fn tool(id: &str, name: &str, state: Value) -> Value {
        json!({"type": "tool", "id": id, "name": name, "state": state,
               "time": {"created": 1796121956000_i64, "ran": 1796121956100_i64, "completed": 1796121957000_i64}})
    }

    #[test]
    fn project_names_match_claude() {
        assert_eq!(
            project_name("/Users/pointilis/Documents/Default Project"),
            "-Users-pointilis-Documents-Default-Project"
        );
        assert_eq!(project_name("/Users/me/my.app/"), "-Users-me-my-app");
    }

    #[test]
    fn real_rows_follow_the_contract() {
        let [Record::Prompt(p)] =
            <[Record; 1]>::try_from(parse("msg_u", "user", v(USER), &[])).unwrap()
        else {
            panic!()
        };
        assert_eq!(p.text, "write JS function for sum");
        assert_eq!(p.session_id, "ses_root");

        let out = parse("msg_a", "assistant", v(ASSISTANT), &[v(REASONING), v(TEXT)]);
        let [Record::Message(m)] = <[Record; 1]>::try_from(out).unwrap() else {
            panic!()
        };
        assert_eq!(m.model, "nemotron-3.5-super-vl-free");
        assert_eq!(
            (
                m.usage.input,
                m.usage.cache_read,
                m.usage.cache_write,
                m.usage.output
            ),
            (1140, 8672, 0, 181 + 48)
        );
        assert_eq!(m.status, Status::Ok);
        assert_eq!(
            m.blocks.iter().map(|b| b.kind.as_str()).collect::<Vec<_>>(),
            ["thinking", "text"]
        );
        assert_eq!(m.timestamp.timestamp_millis(), 1796121950956);

        assert!(parse("msg_i", "idle", v(IDLE), &[]).is_empty());
    }

    #[test]
    fn streaming_response_is_not_read_yet() {
        let mut data = v(ASSISTANT);
        data["time"] = json!({"created": 1796121950956_i64});
        assert!(parse("msg_a", "assistant", data, &[]).is_empty());
    }

    #[test]
    fn tools_map_to_claude_names_with_results() {
        let parts = [
            tool(
                "call_1",
                "bash",
                json!({"status": "completed",
                "input": {"command": "git commit -qm 'Add retries'", "description": "Commit"},
                "content": [{"type": "text", "text": "[main 3c514b0] Add retries\n 1 file changed"}],
                "metadata": {"exit": 0}}),
            ),
            tool(
                "call_2",
                "edit",
                json!({"status": "completed",
                "input": {"filePath": "src/a.rs", "oldString": "secret old", "newString": "secret new"},
                "content": [{"type": "text", "text": "Edit applied"}]}),
            ),
            tool(
                "call_3",
                "bash",
                json!({"status": "completed",
                "input": {"command": "pip install x"},
                "content": [{"type": "text", "text": "zsh: command not found: pip"}],
                "metadata": {"exit": 127}}),
            ),
            tool(
                "call_4",
                "read",
                json!({"status": "error",
                "input": {"filePath": "/Users/me/src/pay/missing.rs"},
                "error": {"type": "ToolExecutionFailure", "message": "File not found"}}),
            ),
            tool(
                "call_5",
                "apply_patch",
                json!({"status": "completed",
                "input": {"patchText": "*** Begin Patch\n*** Update File: src/b.rs\n@@\n-x\n+y\n*** Add File: /Users/me/src/pay/c.rs\n+z\n*** End Patch"},
                "content": [{"type": "text", "text": "ok"}]}),
            ),
            tool(
                "call_6",
                "github_create_issue",
                json!({"status": "completed",
                "input": {"title": "Bug"}, "content": []}),
            ),
            tool(
                "call_7",
                "task",
                json!({"status": "running",
                "input": {"agent": "general", "description": "Find usages"}, "metadata": {}}),
            ),
        ];
        let out = parse("msg_a", "assistant", v(ASSISTANT), &parts);
        let Record::Message(m) = &out[0] else {
            panic!()
        };
        let tools: Vec<_> = m
            .tool_calls
            .iter()
            .map(|t| (t.id.as_str(), t.name.as_str(), t.summary.as_str()))
            .collect();
        assert_eq!(
            tools,
            [
                ("call_1", "Bash", "git commit -qm 'Add retries'"),
                ("call_2", "Edit", "/Users/me/src/pay/src/a.rs"),
                ("call_3", "Bash", "pip install x"),
                ("call_4", "Read", "/Users/me/src/pay/missing.rs"),
                ("call_5", "Edit", "/Users/me/src/pay/src/b.rs"),
                ("call_5#1", "Write", "/Users/me/src/pay/c.rs"),
                ("call_6", "mcp", "Bug"),
                ("call_7", "Agent", "general: Find usages"),
            ]
        );
        assert_eq!(m.tool_calls[6].full_name, "github_create_issue");
        assert_eq!(m.tool_calls[0].git_dirs, ["/Users/me/src/pay"]);
        // Edit contents never become the summary.
        assert!(!format!("{:?}", m.tool_calls).contains("secret"));

        let results: HashMap<_, _> = out[1..]
            .iter()
            .map(|r| match r {
                Record::ToolResult(t) => (t.tool_call_id.as_str(), t),
                _ => panic!("unexpected {r:?}"),
            })
            .collect();
        // The running subagent has no result yet.
        assert_eq!(results.len(), 7);
        assert!(!results["call_1"].is_error);
        assert_eq!(results["call_1"].commits.len(), 1);
        assert!(results["call_3"].is_error);
        assert_eq!(
            results["call_3"].error_text.as_deref(),
            Some("zsh: command not found: pip")
        );
        assert!(results["call_4"].is_error);
        assert_eq!(
            results["call_4"].error_text.as_deref(),
            Some("File not found")
        );
        assert!(!results["call_5"].is_error && !results["call_5#1"].is_error);
    }

    #[test]
    fn real_tool_part_is_read() {
        // From a real opencode 2.4.3 database (search result text shortened).
        let part = v(
            r###"{"type":"tool","id":"call-ba0990d1-5483-4ef0-bd20-96a2b584650c","name":"websearch","executed":false,"state":{"status":"completed","input":{"query":"basi nasi"},"content":[{"type":"text","text":"## [Kenali 4 Tanda Penting Nasi Basi](https://resepkoki.id/4-tanda-nasi-sudah-basi-harus-dibuang)"}]}}"###,
        );
        let mut data = v(ASSISTANT);
        data["finish"] = json!("tool-calls");
        let out = parse("msg_t", "assistant", data, &[v(REASONING), part]);
        let [Record::Message(m), Record::ToolResult(r)] = <[Record; 2]>::try_from(out).unwrap()
        else {
            panic!()
        };
        let t = &m.tool_calls[0];
        assert_eq!(
            (t.name.as_str(), t.full_name.as_str(), t.summary.as_str()),
            ("WebSearch", "websearch", "basi nasi")
        );
        assert_eq!(r.tool_call_id, t.id);
        assert!(!r.is_error);
    }

    #[test]
    fn errors_and_models_become_labels() {
        let mut data = v(ASSISTANT);
        data["error"] = json!({"type": "APIError", "message": "Too many requests", "status": 429});
        data["model"] = json!({"id": "anthropic/claude-sonnet-4.5", "providerID": "openrouter"});
        let [Record::Message(m)] =
            <[Record; 1]>::try_from(parse("msg_e", "assistant", data, &[])).unwrap()
        else {
            panic!()
        };
        assert_eq!(m.status, Status::Error("rate_limit".into()));
        assert_eq!(m.model, "claude-sonnet-4.5");

        assert_eq!(
            status(&json!({"type": "ProviderAuthError", "message": "x"})),
            Status::Error("provider_auth_error".into())
        );
        assert_eq!(
            status(&json!({"type": "APIError", "message": "x"})),
            Status::Error("api_error".into())
        );
        assert_eq!(
            status(&json!({"message": "x"})),
            Status::Error("api_error".into())
        );
    }

    #[test]
    fn subagent_messages_report_under_the_parent_session() {
        let child = Session {
            directory: "/Users/me/src/pay".into(),
            root_id: "ses_root".into(),
            is_subagent: true,
        };
        // Real row: what opencode hands the subagent.
        let data = json!({"time": {"created": 1796122645229_i64},
            "text": "You are a subagent spawned by another session.\nResearch JavaScript error handling best practices."});
        let out = records(&row("msg_cu", "user", &data), &data, &[], &child);
        let [Record::Prompt(p)] = <[Record; 1]>::try_from(out).unwrap() else {
            panic!()
        };
        assert!(p.is_subagent);
        assert_eq!(p.text, "Research JavaScript error handling best practices.");

        let data = v(ASSISTANT);
        let out = records(&row("msg_c", "assistant", &data), &data, &[], &child);
        let [Record::Message(m)] = <[Record; 1]>::try_from(out).unwrap() else {
            panic!()
        };
        assert!(m.is_subagent);
        assert_eq!(m.session_id, "ses_root");
    }

    #[test]
    fn reads_a_database_by_updated_time() {
        let dir = std::env::temp_dir().join(format!("clioilc-opencode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("opencode.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT NOT NULL, parent_id TEXT);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL,
                 seq INTEGER NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL,
                 type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
             INSERT INTO session_v2 VALUES ('ses_root', '/Users/me/src/pay', NULL);
             INSERT INTO session_v2 VALUES ('ses_child', '/Users/me/src/pay', 'ses_root');",
        )
        .unwrap();
        let add = |id: &str, ses: &str, kind: &str, updated: i64, data: &str| {
            conn.execute(
                "INSERT OR REPLACE INTO session_message VALUES (?1, ?2, ?3, 0, 1796121933765, ?4, ?5)",
                rusqlite::params![id, ses, kind, updated, data],
            )
            .unwrap();
        };
        add("msg_u", "ses_root", "user", 100, USER);
        let mut streaming = v(ASSISTANT);
        streaming["time"] = json!({"created": 1796121950956_i64});
        add(
            "msg_a",
            "ses_root",
            "assistant",
            101,
            &streaming.to_string(),
        );
        conn.execute(
            "INSERT INTO session_part VALUES ('msg_a', 'ses_root', 0, 'text', NULL, 0, 0, ?1)",
            [TEXT],
        )
        .unwrap();

        let mut got = Vec::new();
        let cursor = OpencodeReader
            .read_since(&path, 0, &mut |p, r| got.push((p.map(str::to_string), r)))
            .unwrap();
        assert_eq!(cursor, 101);
        // Only the prompt: the response is still streaming.
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0.as_deref(), Some("-Users-me-src-pay"));

        // The response completes: its row is updated in place.
        add("msg_a", "ses_root", "assistant", 105, ASSISTANT);
        add("msg_s", "ses_child", "assistant", 105, ASSISTANT);
        add("msg_x", "ses_root", "brand-new-kind", 106, "{}");
        let mut more = Vec::new();
        let cursor = OpencodeReader
            .read_since(&path, cursor, &mut |_, r| more.push(r))
            .unwrap();
        assert_eq!(cursor, 106);
        let msgs: Vec<_> = more
            .iter()
            .filter_map(|r| match r {
                Record::Message(m) => Some((
                    m.id.as_str(),
                    m.is_subagent,
                    m.session_id.as_str(),
                    m.blocks.len(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            msgs,
            [
                ("msg_a", false, "ses_root", 1),
                ("msg_s", true, "ses_root", 0)
            ]
        );
        drop(conn);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
