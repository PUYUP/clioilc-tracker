//! Reader for OpenAI Codex (CLI and IDE extension).
//!
//! Codex indexes its sessions ("threads") in `~/.codex/state_<N>.sqlite` and
//! writes each one as an append-only JSONL rollout,
//! `~/.codex/sessions/YYYY/MM/DD/rollout-<time>-<thread id>.jsonl`. Rollout
//! lines carry no session id or model, and a response's token usage is logged
//! after its items, so one line alone cannot become a record. The reader is
//! therefore database-driven: threads updated after the cursor are read whole,
//! in order. Every id is taken from the file, so reading again is safe.
//!
//! Tool names are mapped to canonical names (docs/readers.md): shell commands
//! (`shell`, `exec_command`, the JavaScript `exec` tool) -> `Bash`,
//! `apply_patch` -> `Edit`/`Write` per file, `update_plan` -> `TodoWrite`, MCP
//! tools -> `mcp`.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use clioilc_core::reader::DatabaseSource;
use clioilc_core::usage::{
    Message, Prompt, Record, Status, TextBlock, TextKind, ToolCall, ToolResult, Usage,
};
use clioilc_core::{git, home_dir, Reader};
use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Max bytes of tool output kept to look for commits, PRs and exit codes.
const OUTPUT_PREFIX: usize = 16_384;
/// Max bytes of error output kept (the store truncates further after redaction).
const ERROR_PREFIX: usize = 4_096;
/// Context Codex injects into user turns; not something the human typed.
const INJECTED_TAGS: &[&str] = &["environment_context", "user_instructions", "turn_aborted"];

/// Reader for Codex sessions in `~/.codex` (or `$CODEX_HOME`).
#[derive(Debug, Default, Clone, Copy)]
pub struct CodexReader;

impl Reader for CodexReader {
    fn name(&self) -> &'static str {
        "codex"
    }

    fn default_watch_dir(&self) -> Result<PathBuf> {
        codex_home()
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["jsonl"]
    }

    fn database(&self) -> Option<&dyn DatabaseSource> {
        Some(self)
    }
}

fn codex_home() -> Result<PathBuf> {
    match std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(home_dir()?.join(".codex")),
    }
}

impl DatabaseSource for CodexReader {
    /// `state_<N>.sqlite`: Codex bumps N on incompatible migrations, so the
    /// newest one is current.
    fn path(&self) -> Result<PathBuf> {
        let home = codex_home()?;
        let newest = std::fs::read_dir(&home)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                let n: u32 = name
                    .strip_prefix("state_")?
                    .strip_suffix(".sqlite")?
                    .parse()
                    .ok()?;
                Some((n, e.path()))
            })
            .max_by_key(|(n, _)| *n);
        Ok(newest.map_or_else(|| home.join("state_5.sqlite"), |(_, p)| p))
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

        let mut next = cursor;
        let mut unknown = 0u64;
        for thread in load_threads(&conn, cursor)? {
            next = next.max(thread.updated_ms);
            let project = project_name(&thread.cwd);
            match read_rollout(&thread, &mut |r| out(Some(&project), r)) {
                Ok(n) => unknown += n,
                // Deleted with its thread, or not written yet.
                Err(e) if is_not_found(&e) => {}
                Err(e) => eprintln!("[codex] {}: {e:#}", thread.rollout_path),
            }
        }
        if unknown > 0 {
            eprintln!("[codex] {unknown} line(s) in an unknown format were skipped");
        }
        Ok(next)
    }
}

fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// A row of Codex's `threads` table.
struct Thread {
    id: String,
    rollout_path: String,
    cwd: String,
    branch: Option<String>,
    model: Option<String>,
    /// The thread that spawned this one, for subagents.
    parent: Option<String>,
    is_subagent: bool,
    updated_ms: i64,
}

/// Threads updated after `cursor` (ms), oldest first. Columns added by later
/// Codex versions are read only when present.
fn load_threads(conn: &Connection, cursor: i64) -> Result<Vec<Thread>> {
    let cols: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('threads')")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let has = |c: &str| cols.iter().any(|x| x == c);
    let opt = |c: &'static str| if has(c) { c } else { "NULL" };
    let updated = if has("updated_at_ms") {
        "COALESCE(updated_at_ms, updated_at * 1000)"
    } else {
        "updated_at * 1000"
    };
    let has_edges: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'thread_spawn_edges')",
        [],
        |r| r.get(0),
    )?;
    let parent = if has_edges {
        "(SELECT parent_thread_id FROM thread_spawn_edges e WHERE e.child_thread_id = threads.id)"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT id, rollout_path, cwd, {branch}, {model}, source, {parent}, {updated} AS u
         FROM threads WHERE u > ?1 ORDER BY u ASC, id ASC",
        branch = opt("git_branch"),
        model = opt("model"),
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([cursor], |r| {
        let source: Option<String> = r.get(5)?;
        let parent: Option<String> = r.get(6)?;
        Ok(Thread {
            id: r.get(0)?,
            rollout_path: r.get(1)?,
            cwd: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            branch: r
                .get::<_, Option<String>>(3)?
                .filter(|b| !b.is_empty() && b != "HEAD"),
            model: r.get::<_, Option<String>>(4)?.filter(|m| !m.is_empty()),
            is_subagent: parent.is_some()
                || source.is_some_and(|s| s.starts_with(r#"{"subagent""#)),
            parent,
            updated_ms: r.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Format project name the Claude Code way (`/foo/bar` -> `-foo-bar`).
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

/// Reads a whole rollout; returns how many complete lines were not JSON. A
/// last line without its newline is still being written and is left for the
/// next read.
fn read_rollout(thread: &Thread, out: &mut dyn FnMut(Record)) -> Result<u64> {
    let file = std::fs::File::open(&thread.rollout_path)?;
    let mut input = BufReader::with_capacity(256 * 1024, file);
    let mut session = Session::new(thread);
    let mut buf = Vec::with_capacity(64 * 1024);
    let mut unknown = 0;
    loop {
        buf.clear();
        if input.read_until(b'\n', &mut buf)? == 0 || buf.last() != Some(&b'\n') {
            break;
        }
        if buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Value>(&buf) {
            Ok(line) => session.line(&line, out),
            Err(_) => unknown += 1,
        }
    }
    Ok(unknown)
}

/// State carried across the lines of one rollout.
struct Session {
    /// This thread's own id: prompt ids are made from it.
    thread_id: String,
    /// The id records report: the parent's for subagents.
    session_id: String,
    is_subagent: bool,
    branch: Option<String>,
    cwd: Option<String>,
    model: String,
    speed: Option<String>,
    pending: Pending,
    /// Newer Codex logs `token_usage_record` with the response id; older
    /// versions only `token_count`.
    has_usage_records: bool,
    /// `apply_patch` calls touching several files become one tool call per
    /// file; the extra ids get the call's result too.
    extra_ids: HashMap<String, Vec<String>>,
}

/// Items of the response in progress, waiting for its usage line.
#[derive(Default)]
struct Pending {
    first_id: Option<String>,
    blocks: Vec<TextBlock>,
    tool_calls: Vec<ToolCall>,
}

impl Session {
    fn new(t: &Thread) -> Self {
        Session {
            thread_id: t.id.clone(),
            session_id: t.parent.clone().unwrap_or_else(|| t.id.clone()),
            is_subagent: t.is_subagent,
            branch: t.branch.clone(),
            cwd: (!t.cwd.is_empty()).then(|| t.cwd.clone()),
            model: t.model.clone().unwrap_or_else(|| "unknown".into()),
            speed: None,
            pending: Pending::default(),
            has_usage_records: false,
            extra_ids: HashMap::new(),
        }
    }

    fn line(&mut self, line: &Value, out: &mut dyn FnMut(Record)) {
        let raw_ts = line["timestamp"].as_str().unwrap_or_default();
        let ts = DateTime::parse_from_rfc3339(raw_ts)
            .ok()
            .map(|t| t.with_timezone(&Utc));
        let p = &line["payload"];
        match line["type"].as_str().unwrap_or_default() {
            "session_meta" => {
                if self.cwd.is_none() {
                    self.cwd = str_of(&p["cwd"]);
                }
            }
            "turn_context" => {
                if let Some(m) = str_of(&p["model"]) {
                    self.model = m;
                }
                if let Some(c) = str_of(&p["cwd"]) {
                    self.cwd = Some(c);
                }
            }
            "response_item" => self.item(p, raw_ts, ts, out),
            "token_usage_record" => {
                self.has_usage_records = true;
                let id = str_of(&p["response_id"]);
                self.flush(id, usage(&p["usage"]), ts, out);
            }
            "event_msg" => match p["type"].as_str().unwrap_or_default() {
                "user_message" => self.prompt(p, raw_ts, ts, out),
                "token_count" if !self.has_usage_records => {
                    self.flush(None, usage(&p["info"]["last_token_usage"]), ts, out);
                }
                "thread_settings_applied" => {
                    if let Some(tier) = str_of(&p["thread_settings"]["service_tier"]) {
                        self.speed = Some(speed_label(&tier));
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn item(
        &mut self,
        p: &Value,
        raw_ts: &str,
        ts: Option<DateTime<Utc>>,
        out: &mut dyn FnMut(Record),
    ) {
        let kind = p["type"].as_str().unwrap_or_default();
        match kind {
            "message" if p["role"] == "assistant" => {
                self.note_item(p, raw_ts);
                for c in p["content"].as_array().into_iter().flatten() {
                    if c["type"] == "output_text" {
                        self.pending
                            .blocks
                            .extend(text_block(TextKind::Text, &c["text"]));
                    }
                }
            }
            "reasoning" => {
                self.note_item(p, raw_ts);
                for s in p["summary"].as_array().into_iter().flatten() {
                    self.pending
                        .blocks
                        .extend(text_block(TextKind::Thinking, &s["text"]));
                }
            }
            "function_call" | "custom_tool_call" | "local_shell_call" | "web_search_call" => {
                self.note_item(p, raw_ts);
                let calls = self.tool_calls(kind, p);
                self.pending.tool_calls.extend(calls);
            }
            "function_call_output" | "custom_tool_call_output" => {
                let Some(call_id) = str_of(&p["call_id"]) else {
                    return;
                };
                let outcome = Outcome::of(&p["output"]);
                let (commits, prs) = if outcome.failed {
                    (Vec::new(), Vec::new())
                } else {
                    (
                        git::parse_output(&outcome.text),
                        git::parse_prs(&outcome.text),
                    )
                };
                let error_text = outcome
                    .failed
                    .then(|| truncate(outcome.text.trim(), ERROR_PREFIX).to_string())
                    .filter(|t| !t.is_empty());
                let extra = self.extra_ids.remove(&call_id).unwrap_or_default();
                for id in std::iter::once(call_id).chain(extra) {
                    out(Record::ToolResult(ToolResult {
                        tool_call_id: id,
                        is_error: outcome.failed,
                        error_text: error_text.clone(),
                        timestamp: ts,
                        commits: commits.clone(),
                        prs: prs.clone(),
                    }));
                }
            }
            _ => {}
        }
    }

    /// Remembers the first item of the response in progress: its id names
    /// the response when the log has no response id.
    fn note_item(&mut self, p: &Value, raw_ts: &str) {
        if self.pending.first_id.is_none() {
            self.pending.first_id = str_of(&p["id"])
                .or_else(|| str_of(&p["call_id"]))
                .or_else(|| Some(format!("{}:{raw_ts}", self.thread_id)));
        }
    }

    /// Ends the response in progress with its usage.
    fn flush(
        &mut self,
        response_id: Option<String>,
        usage: Usage,
        ts: Option<DateTime<Utc>>,
        out: &mut dyn FnMut(Record),
    ) {
        let pending = std::mem::take(&mut self.pending);
        let Some(timestamp) = ts else {
            return;
        };
        let Some(id) = response_id.or_else(|| pending.first_id.clone()) else {
            return;
        };
        out(Record::Message(Message {
            line_id: pending.first_id.unwrap_or_else(|| id.clone()),
            id,
            session_id: self.session_id.clone(),
            is_subagent: self.is_subagent,
            timestamp,
            model: self.model.clone(),
            status: Status::Ok,
            usage,
            speed: self.speed.clone(),
            blocks: pending.blocks,
            tool_calls: pending.tool_calls,
            branch: self.branch.clone(),
        }));
    }

    fn prompt(
        &mut self,
        p: &Value,
        raw_ts: &str,
        ts: Option<DateTime<Utc>>,
        out: &mut dyn FnMut(Record),
    ) {
        let Some(timestamp) = ts else {
            return;
        };
        let mut text = strip_injected(p["message"].as_str().unwrap_or_default());
        let images = ["images", "local_images"]
            .iter()
            .any(|k| p[k].as_array().is_some_and(|a| !a.is_empty()));
        if images {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str("[image]");
        }
        if text.is_empty() {
            return;
        }
        out(Record::Prompt(Prompt {
            id: format!("{}:{raw_ts}", self.thread_id),
            session_id: self.session_id.clone(),
            is_subagent: self.is_subagent,
            timestamp,
            text,
            branch: self.branch.clone(),
        }));
    }

    fn tool_calls(&mut self, kind: &str, p: &Value) -> Vec<ToolCall> {
        let Some(id) = str_of(&p["call_id"]).or_else(|| str_of(&p["id"])) else {
            return Vec::new();
        };
        let raw_name = match kind {
            "local_shell_call" => "local_shell".to_string(),
            "web_search_call" => "web_search".to_string(),
            _ => str_of(&p["name"]).unwrap_or_default(),
        };
        let namespace = str_of(&p["namespace"]);
        let full_name = match &namespace {
            Some(ns) => format!("{ns}__{raw_name}"),
            None => raw_name.clone(),
        };
        // function_call: JSON-encoded arguments; custom_tool_call: free text.
        let input = p["input"].as_str().unwrap_or_default();
        let args: Value = match &p["arguments"] {
            Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
            other => other.clone(),
        };
        let cwd = self.cwd.clone();
        let call = |name: &str, summary: String| ToolCall {
            id: id.clone(),
            name: name.to_string(),
            full_name: full_name.clone(),
            summary,
            git_dirs: Vec::new(),
        };

        let action = match raw_name.as_str() {
            "shell" | "container.exec" | "shell_command" | "exec_command" | "unified_exec" => {
                Action::Shell {
                    cmds: command_of(&args).into_iter().collect(),
                    workdir: str_of(&args["workdir"]).or_else(|| str_of(&args["cwd"])),
                    source: String::new(),
                }
            }
            "local_shell" => Action::Shell {
                cmds: command_of(&p["action"]).into_iter().collect(),
                workdir: str_of(&p["action"]["working_directory"]),
                source: String::new(),
            },
            "apply_patch" => {
                let patch = if input.is_empty() {
                    str_of(&args["input"])
                        .or_else(|| str_of(&args["patch"]))
                        .unwrap_or_default()
                } else {
                    input.to_string()
                };
                Action::Patch(patch_files(&patch))
            }
            // Code mode: a JavaScript snippet calling `tools.<name>(...)`.
            "exec" if !input.is_empty() => code_mode(input),
            "update_plan" => Action::Named(
                "TodoWrite",
                first_str(&[&args["explanation"], &args["plan"][0]["step"]]),
            ),
            "view_image" => Action::Named("Read", first_str(&[&args["path"]])),
            "read_file" => Action::Named("Read", first_str(&[&args["file_path"], &args["path"]])),
            "list_dir" => Action::Named("Glob", first_str(&[&args["dir_path"], &args["path"]])),
            "grep_files" => Action::Named(
                "Grep",
                [str_of(&args["pattern"]), str_of(&args["path"])]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(": "),
            ),
            "web_search" | "search" => Action::Named(
                "WebSearch",
                first_str(&[&p["action"]["query"], &args["query"], &args["q"]]),
            ),
            "spawn_agent" => Action::Named(
                "Agent",
                first_str(&[&args["agent_type"], &args["message"], &args["task"]]),
            ),
            "request_user_input" => Action::Named(
                "AskUserQuestion",
                args["questions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|q| q["question"].as_str())
                    .collect::<Vec<_>>()
                    .join(" | "),
            ),
            name if namespace.is_some() || is_mcp_name(name) => {
                Action::Named("mcp", summarize(&args, input))
            }
            _ => Action::Other(summarize(&args, input)),
        };

        match action {
            Action::Shell {
                cmds,
                workdir,
                source,
            } => {
                let dir = workdir.or(cwd);
                let mut git_dirs: Vec<String> = Vec::new();
                for cmd in &cmds {
                    for d in git::commit_dirs(cmd, dir.as_deref()) {
                        if !git_dirs.contains(&d) {
                            git_dirs.push(d);
                        }
                    }
                }
                let summary = if cmds.is_empty() {
                    source.trim().to_string()
                } else {
                    cmds.join("\n")
                };
                vec![ToolCall {
                    git_dirs,
                    ..call("Bash", summary)
                }]
            }
            Action::Patch(files) => {
                if files.is_empty() {
                    return vec![call("Edit", String::new())];
                }
                let calls: Vec<ToolCall> = files
                    .into_iter()
                    .enumerate()
                    .map(|(i, (name, path))| ToolCall {
                        id: if i == 0 {
                            id.clone()
                        } else {
                            format!("{id}#{i}")
                        },
                        ..call(name, absolute(&path, cwd.as_deref()))
                    })
                    .collect();
                if calls.len() > 1 {
                    let extra = calls[1..].iter().map(|c| c.id.clone()).collect();
                    self.extra_ids.insert(id.clone(), extra);
                }
                calls
            }
            Action::Named(name, summary) => vec![call(name, summary)],
            Action::Other(summary) => vec![call(&raw_name, summary)],
        }
    }
}

/// What a tool call did, in canonical terms.
enum Action {
    Shell {
        cmds: Vec<String>,
        workdir: Option<String>,
        /// Shown when no command could be extracted (code mode).
        source: String,
    },
    /// Files an `apply_patch` touched: (`Edit` | `Write`, path).
    Patch(Vec<(&'static str, String)>),
    Named(&'static str, String),
    /// Unknown tool: kept under its own name.
    Other(String),
}

/// Code mode (`exec`): a script calling `tools.exec_command({cmd: ...})`,
/// `tools.apply_patch(...)` and others. Commands given as string literals
/// are extracted; computed ones leave the script itself as the summary.
fn code_mode(script: &str) -> Action {
    static CMD: OnceLock<Regex> = OnceLock::new();
    static WORKDIR: OnceLock<Regex> = OnceLock::new();
    static TOOL: OnceLock<Regex> = OnceLock::new();
    let cmd_re = CMD
        .get_or_init(|| Regex::new(r#"\bcmd"?\s*:\s*"((?:[^"\\]|\\.)*)""#).expect("valid regex"));
    let workdir_re = WORKDIR.get_or_init(|| {
        Regex::new(r#"\bworkdir"?\s*:\s*"((?:[^"\\]|\\.)*)""#).expect("valid regex")
    });
    let tool_re =
        TOOL.get_or_init(|| Regex::new(r"\btools\.([A-Za-z_][A-Za-z0-9_]*)").expect("valid regex"));

    let mut tools: Vec<&str> = Vec::new();
    for c in tool_re.captures_iter(script) {
        let name = c.get(1).map_or("", |m| m.as_str());
        if !tools.contains(&name) {
            tools.push(name);
        }
    }
    if tools.contains(&"exec_command") {
        let unescape = |s: &str| {
            serde_json::from_str::<String>(&format!("\"{s}\"")).unwrap_or_else(|_| s.to_string())
        };
        return Action::Shell {
            cmds: cmd_re
                .captures_iter(script)
                .map(|c| unescape(&c[1]))
                .collect(),
            workdir: workdir_re.captures(script).map(|c| unescape(&c[1])),
            source: script.to_string(),
        };
    }
    if tools.contains(&"apply_patch") {
        return Action::Patch(patch_files(script));
    }
    Action::Other(tools.join(", "))
}

/// Files named in an `apply_patch` patch (also inside a JS string literal,
/// where newlines are `\n`).
fn patch_files(patch: &str) -> Vec<(&'static str, String)> {
    static FILE: OnceLock<Regex> = OnceLock::new();
    let re = FILE.get_or_init(|| {
        Regex::new(r#"\*\*\* (Add|Update|Delete) File: ([^\n\r\\"`]+)"#).expect("valid regex")
    });
    let mut out: Vec<(&'static str, String)> = Vec::new();
    for c in re.captures_iter(patch) {
        let path = c[2].trim().to_string();
        if path.is_empty() || out.iter().any(|(_, p)| *p == path) {
            continue;
        }
        let name = if &c[1] == "Add" { "Write" } else { "Edit" };
        out.push((name, path));
    }
    out
}

fn absolute(path: &str, cwd: Option<&str>) -> String {
    match cwd {
        Some(dir) if !Path::new(path).is_absolute() => {
            Path::new(dir).join(path).to_string_lossy().into_owned()
        }
        _ => path.to_string(),
    }
}

/// A shell call's command: a string, or an argv whose script follows
/// `-c`/`-lc` (`["bash", "-lc", "ls"]`).
fn command_of(args: &Value) -> Option<String> {
    let cmd = if args["cmd"].is_string() {
        &args["cmd"]
    } else {
        &args["command"]
    };
    match cmd {
        Value::String(s) => Some(s.clone()),
        Value::Array(argv) => {
            let words: Vec<&str> = argv.iter().filter_map(Value::as_str).collect();
            match words.as_slice() {
                [.., flag, script] if matches!(*flag, "-c" | "-lc") => Some(script.to_string()),
                [] => None,
                _ => Some(words.join(" ")),
            }
        }
        _ => None,
    }
    .filter(|s| !s.trim().is_empty())
}

/// MCP tool names carry the server name (`server__tool`, `mcp__server__tool`,
/// `server.tool`), which can reveal private integrations.
fn is_mcp_name(name: &str) -> bool {
    name.starts_with("mcp") || name.contains("__") || name.contains('.')
}

/// One or two short string arguments describing the call.
fn summarize(args: &Value, input: &str) -> String {
    let parts: Vec<&str> = match args {
        Value::Object(map) => map
            .values()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 300)
            .take(2)
            .collect(),
        _ => vec![input.lines().next().unwrap_or_default().trim()],
    };
    parts.join(": ")
}

fn first_str(values: &[&Value]) -> String {
    values
        .iter()
        .filter_map(|v| v.as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// What a tool call's output says: its text (bounded) and whether it failed.
#[derive(Default)]
struct Outcome {
    text: String,
    failed: bool,
}

impl Outcome {
    fn of(output: &Value) -> Self {
        let mut o = Outcome::default();
        o.add(output, 0);
        o.failed |= text_says_failed(&o.text);
        o
    }

    fn add(&mut self, v: &Value, depth: u8) {
        if depth > 4 {
            return;
        }
        match v {
            Value::String(s) => match serde_json::from_str::<Value>(s) {
                // Shell results are often a JSON object in a string.
                Ok(inner @ Value::Object(_)) => self.add(&inner, depth + 1),
                _ => self.push(s),
            },
            Value::Array(items) => {
                for item in items {
                    self.add(item, depth + 1);
                }
            }
            Value::Object(map) => {
                if map.get("success") == Some(&Value::Bool(false)) {
                    self.failed = true;
                }
                for code in [&v["exit_code"], &v["metadata"]["exit_code"]] {
                    if code.as_i64().is_some_and(|c| c != 0) {
                        self.failed = true;
                    }
                }
                for key in ["text", "output", "content", "body", "stdout", "stderr"] {
                    if let Some(inner) = map.get(key) {
                        self.add(inner, depth + 1);
                    }
                }
            }
            _ => {}
        }
    }

    fn push(&mut self, s: &str) {
        let room = OUTPUT_PREFIX.saturating_sub(self.text.len());
        if room == 0 || s.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.text.push('\n');
        }
        self.text.push_str(truncate(s, room));
    }
}

/// Exit codes and script errors printed in plain-text tool output.
fn text_says_failed(text: &str) -> bool {
    static FAILED: OnceLock<Regex> = OnceLock::new();
    let re = FAILED.get_or_init(|| {
        Regex::new(
            r"(?m)^(?:Exit code:?|Process exited with code) (-?\d+)|^Script (?:failed|error|errored|threw)",
        )
        .expect("valid regex")
    });
    re.captures_iter(text)
        .any(|c| c.get(1).is_none_or(|code| code.as_str() != "0"))
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    &s[..cut]
}

/// OpenAI usage counts cached tokens inside `input_tokens`; the contract
/// wants new input only. `output_tokens` already includes reasoning.
fn usage(u: &Value) -> Usage {
    let n = |k: &str| u[k].as_u64().unwrap_or(0);
    let cache_read = n("cached_input_tokens");
    let cache_write = n("cache_write_input_tokens");
    Usage {
        input: n("input_tokens").saturating_sub(cache_read + cache_write),
        cache_write,
        cache_read,
        output: n("output_tokens"),
        cache_write_5m: None,
        cache_write_1h: None,
    }
}

/// OpenAI service tiers: `priority` is the faster, pricier one.
fn speed_label(tier: &str) -> String {
    match tier {
        "priority" | "fast" => "fast".into(),
        "default" | "auto" | "" => "standard".into(),
        other => other.into(),
    }
}

fn str_of(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(String::from)
}

fn text_block(kind: TextKind, text: &Value) -> Option<TextBlock> {
    text.as_str()
        .filter(|t| !t.trim().is_empty())
        .map(|t| TextBlock {
            kind,
            text: t.to_string(),
        })
}

fn strip_injected(text: &str) -> String {
    let mut out = text.to_string();
    for tag in INJECTED_TAGS {
        let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
        while let Some(start) = out.find(&open) {
            let end = out[start..]
                .find(&close)
                .map_or(out.len(), |i| start + i + close.len());
            out.replace_range(start..end, "");
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread() -> Thread {
        Thread {
            id: "th-1".into(),
            rollout_path: String::new(),
            cwd: "/w/app".into(),
            branch: Some("main".into()),
            model: None,
            parent: None,
            is_subagent: false,
            updated_ms: 0,
        }
    }

    /// Feeds rollout lines through a session; what comes out must follow
    /// the reader contract.
    fn run(t: &Thread, lines: &[&str]) -> Vec<Record> {
        let mut session = Session::new(t);
        let mut records = Vec::new();
        for line in lines {
            let v: Value = serde_json::from_str(line).expect("test line is JSON");
            session.line(&v, &mut |r| records.push(r));
        }
        clioilc_core::contract::assert_conforms("codex", Some("-w-app"), &records);
        records
    }

    // Shapes copied from a real Codex 0.171 rollout (ids shortened).
    const META: &str = r#"{"timestamp":"2026-11-20T05:07:10.544Z","type":"session_meta","payload":{"session_id":"th-1","id":"th-1","timestamp":"2026-11-20T05:07:05.599Z","cwd":"/w/app","originator":"codex_vscode","cli_version":"0.171.0","source":"vscode","model_provider":"openai"}}"#;
    const TURN: &str = r#"{"timestamp":"2026-11-20T05:07:11.021Z","type":"turn_context","payload":{"turn_id":"t1","cwd":"/w/app","model":"gpt-6-luna","effort":"medium"}}"#;
    const ENV: &str = r#"{"timestamp":"2026-11-20T05:07:11.020Z","type":"response_item","payload":{"type":"message","id":"msg_env","role":"user","content":[{"type":"input_text","text":"<environment_context>\n  <cwd>/w/app</cwd>\n</environment_context>"}]}}"#;
    const USER: &str = r#"{"timestamp":"2026-11-20T05:07:11.035Z","type":"event_msg","payload":{"type":"user_message","client_id":"c1","message":"test this session\n","images":[],"local_images":[],"text_elements":[]}}"#;
    const SAY: &str = r#"{"timestamp":"2026-11-20T05:07:12.580Z","type":"response_item","payload":{"type":"message","status":"completed","id":"msg_a1","role":"assistant","content":[{"type":"output_text","text":"I'll check the scripts.","annotations":[]}],"phase":"commentary"}}"#;
    const CALL: &str = r#"{"timestamp":"2026-11-20T05:07:14.352Z","type":"response_item","payload":{"type":"custom_tool_call","id":"ctc_1","status":"completed","call_id":"call_1","name":"exec","input":"const r = await tools.exec_command({cmd:\"cd api && git commit -qm \\\"Fix login\\\"\",\"workdir\":\"/w/app\",\"yield_time_ms\":10000}); text(r.output)\n"}}"#;
    const USAGE: &str = r#"{"timestamp":"2026-11-20T05:07:14.357Z","type":"token_usage_record","payload":{"thread_id":"th-1","turn_id":"t1","response_id":"resp_1","usage":{"input_tokens":13982,"cached_input_tokens":10624,"cache_write_input_tokens":0,"output_tokens":138,"reasoning_output_tokens":0,"total_tokens":14120}}}"#;
    const OUTPUT: &str = r#"{"timestamp":"2026-11-20T05:07:16.323Z","type":"response_item","payload":{"type":"custom_tool_call_output","id":"ctco_1","call_id":"call_1","output":[{"type":"input_text","text":"Script completed\nWall time 0.6 seconds\nOutput:\n"},{"type":"input_text","text":"{\"chunk_id\":\"a\",\"exit_code\":0,\"output\":\"[main 3c514b0] Fix login\\n 1 file changed\\n\"}"}]}}"#;
    const COUNT: &str = r#"{"timestamp":"2026-11-20T05:07:16.323Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":13982,"cached_input_tokens":10624,"output_tokens":138}}}}"#;
    const REASON: &str = r#"{"timestamp":"2026-11-20T05:07:17.861Z","type":"response_item","payload":{"type":"reasoning","id":"rs_2","summary":[{"type":"summary_text","text":"Look at the tests"}],"encrypted_content":"gAAAA"}}"#;
    const PATCH: &str = r#"{"timestamp":"2026-11-20T05:07:19.841Z","type":"response_item","payload":{"type":"custom_tool_call","id":"ctc_2","status":"completed","call_id":"call_2","name":"apply_patch","input":"*** Begin Patch\n*** Update File: src/a.rs\n@@\n-x\n+y\n*** Add File: /w/app/src/b.rs\n+z\n*** End Patch\n"}}"#;
    const USAGE2: &str = r#"{"timestamp":"2026-11-20T05:07:19.889Z","type":"token_usage_record","payload":{"response_id":"resp_2","usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":20,"reasoning_output_tokens":5}}}"#;
    const FAILED: &str = r#"{"timestamp":"2026-11-20T05:07:19.960Z","type":"response_item","payload":{"type":"custom_tool_call_output","id":"ctco_2","call_id":"call_2","output":"Script failed\nError: patch did not apply"}}"#;

    #[test]
    fn reads_a_turn() {
        let got = run(
            &thread(),
            &[
                META, TURN, ENV, USER, SAY, CALL, USAGE, OUTPUT, COUNT, REASON, PATCH, USAGE2,
                FAILED, COUNT,
            ],
        );

        let prompts: Vec<_> = got
            .iter()
            .filter_map(|r| match r {
                Record::Prompt(p) => Some((p.id.as_str(), p.text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            prompts,
            [("th-1:2026-11-20T05:07:11.035Z", "test this session")]
        );

        let msgs: Vec<&Message> = got
            .iter()
            .filter_map(|r| match r {
                Record::Message(m) => Some(m),
                _ => None,
            })
            .collect();
        assert_eq!(msgs.len(), 2, "token_count must not add messages");
        let m = msgs[0];
        assert_eq!((m.id.as_str(), m.line_id.as_str()), ("resp_1", "msg_a1"));
        assert_eq!(
            (m.session_id.as_str(), m.model.as_str()),
            ("th-1", "gpt-6-luna")
        );
        assert_eq!(m.branch.as_deref(), Some("main"));
        assert_eq!(
            (m.usage.input, m.usage.cache_read, m.usage.output),
            (13982 - 10624, 10624, 138)
        );
        assert_eq!(m.blocks[0].text, "I'll check the scripts.");
        let c = &m.tool_calls[0];
        assert_eq!(
            (c.id.as_str(), c.name.as_str(), c.full_name.as_str()),
            ("call_1", "Bash", "exec")
        );
        assert_eq!(c.summary, r#"cd api && git commit -qm "Fix login""#);
        assert_eq!(c.git_dirs, ["/w/app/api"]);

        let m = msgs[1];
        assert_eq!(m.id, "resp_2");
        assert_eq!(m.blocks[0].kind, TextKind::Thinking);
        let files: Vec<_> = m
            .tool_calls
            .iter()
            .map(|c| (c.id.as_str(), c.name.as_str(), c.summary.as_str()))
            .collect();
        assert_eq!(
            files,
            [
                ("call_2", "Edit", "/w/app/src/a.rs"),
                ("call_2#1", "Write", "/w/app/src/b.rs"),
            ]
        );

        let results: Vec<_> = got
            .iter()
            .filter_map(|r| match r {
                Record::ToolResult(t) => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 3);
        assert!(!results[0].is_error);
        assert_eq!(results[0].commits[0].hash, "3c514b0");
        assert!(results[1].is_error && results[2].is_error);
        assert_eq!(results[2].tool_call_id, "call_2#1");
        assert!(results[1]
            .error_text
            .as_deref()
            .is_some_and(|e| e.contains("patch did not apply")));
    }

    #[test]
    fn older_logs_without_usage_records_use_token_count() {
        let shell = r#"{"timestamp":"2026-01-10T01:00:00Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"bash\",\"-lc\",\"ls -la\"],\"workdir\":\"/w/app\"}","call_id":"call_s"}}"#;
        let out = r#"{"timestamp":"2026-01-10T01:00:01Z","type":"response_item","payload":{"type":"function_call_output","call_id":"call_s","output":"{\"output\":\"ls: x: No such file\",\"metadata\":{\"exit_code\":1}}"}}"#;
        let got = run(&thread(), &[TURN, shell, COUNT, out, COUNT]);
        let [Record::Message(m), Record::ToolResult(r)] = got.as_slice() else {
            panic!("expected a message and a result, got {got:?}");
        };
        assert_eq!(m.id, "call_s");
        assert_eq!(m.usage.input, 13982 - 10624);
        assert_eq!(
            (
                m.tool_calls[0].name.as_str(),
                m.tool_calls[0].summary.as_str()
            ),
            ("Bash", "ls -la")
        );
        assert!(r.is_error);
        assert_eq!(r.error_text.as_deref(), Some("ls: x: No such file"));
    }

    #[test]
    fn subagents_report_their_parent_and_mcp_names_are_hidden() {
        let t = Thread {
            parent: Some("th-parent".into()),
            is_subagent: true,
            ..thread()
        };
        let mcp = r#"{"timestamp":"2026-11-20T05:07:14.352Z","type":"response_item","payload":{"type":"function_call","name":"acme_crm__lookup","arguments":"{\"customer\":\"Ana\"}","call_id":"call_m"}}"#;
        let got = run(&t, &[TURN, USER, mcp, USAGE]);
        let [Record::Prompt(p), Record::Message(m)] = got.as_slice() else {
            panic!("got {got:?}");
        };
        assert!(p.is_subagent && m.is_subagent);
        assert_eq!(
            (p.session_id.as_str(), m.session_id.as_str()),
            ("th-parent", "th-parent")
        );
        assert_eq!(p.id, "th-1:2026-11-20T05:07:11.035Z");
        let c = &m.tool_calls[0];
        assert_eq!(
            (c.name.as_str(), c.full_name.as_str()),
            ("mcp", "acme_crm__lookup")
        );
    }

    #[test]
    fn skips_injected_and_unfinished_items() {
        // Developer/user context messages are not prompts; items without a
        // usage line yet are left for the next read.
        let got = run(&thread(), &[META, TURN, ENV, SAY, CALL]);
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn project_names_follow_claude_code() {
        assert_eq!(
            project_name("/Volumes/SSD1/my app/"),
            "-Volumes-SSD1-my-app"
        );
        assert_eq!(project_name(""), "-");
    }

    #[test]
    fn reads_threads_from_the_state_database() {
        let dir = std::env::temp_dir().join(format!("clioilc-codex-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rollout = dir.join("rollout.jsonl");
        // The last line has no newline yet: Codex is still writing it.
        std::fs::write(
            &rollout,
            format!("{META}\n{TURN}\n{USER}\nnot json\n{SAY}\n{USAGE}\n{{\"timestamp\":"),
        )
        .unwrap();
        let db = dir.join("state_5.sqlite");
        let _ = std::fs::remove_file(&db);
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(&format!(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL,
                created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, source TEXT NOT NULL,
                cwd TEXT NOT NULL, git_branch TEXT, model TEXT, updated_at_ms INTEGER);
             CREATE TABLE thread_spawn_edges (parent_thread_id TEXT NOT NULL,
                child_thread_id TEXT NOT NULL PRIMARY KEY, status TEXT NOT NULL);
             INSERT INTO threads VALUES ('th-1', '{}', 1, 1796101663, 'vscode', '/w/app', 'main', 'gpt-6-luna', 1796101663442);",
            rollout.display()
        ))
        .unwrap();
        drop(conn);

        let mut got = Vec::new();
        let next = CodexReader
            .read_since(&db, 0, &mut |project, r| {
                got.push((project.map(String::from), r))
            })
            .unwrap();
        assert_eq!(next, 1796101663442);
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got.iter().all(|(p, _)| p.as_deref() == Some("-w-app")));

        // Nothing new after the cursor.
        let mut again = 0;
        CodexReader
            .read_since(&db, next, &mut |_, _| again += 1)
            .unwrap();
        assert_eq!(again, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
