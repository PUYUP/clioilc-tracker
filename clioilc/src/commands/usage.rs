use crate::readers;
use anyhow::{Context, Result};
use clap::ValueEnum;
use clioilc_core::usage_db::{GroupBy, ReportRow};
use clioilc_core::{watcher, DatabaseSource, Reader, Roots, Store, UsageDb, WatchRoot};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Parses log lines with a reader and stores the records.
pub struct Ingest<'a> {
    reader: &'a dyn Reader,
    roots: Roots,
    db: UsageDb,
    pub records: u64,
}

impl<'a> Ingest<'a> {
    /// Roots are added with [`Ingest::add_root`]: a file outside every root
    /// is stored without a project.
    pub fn open(store: &Store, reader: &'a dyn Reader) -> Result<Self> {
        Ok(Self {
            reader,
            roots: Roots::new(),
            db: UsageDb::open(&store.usage_db_path())?,
            records: 0,
        })
    }

    pub fn reader_name(&self) -> &'static str {
        self.reader.name()
    }

    pub fn add_root(&mut self, root: &WatchRoot) {
        self.roots.add([root.clone()]);
    }

    pub fn line(&mut self, path: &Path, line: &[u8]) -> Result<()> {
        let records = self.reader.parse_line(line);
        if records.is_empty() {
            return Ok(());
        }
        let (project, profile) = match self.roots.resolve(path) {
            Some((root, rel)) => (self.reader.project_name(rel), root.profile.as_deref()),
            None => (None, None),
        };
        for record in &records {
            self.db
                .insert_from(self.reader.name(), project.as_deref(), profile, record)?;
            self.records += 1;
        }
        Ok(())
    }

    /// Store what was read, then look up the git commits of shell commands
    /// that just finished (see `clioilc_core::git`).
    pub fn commit(&mut self) -> Result<()> {
        self.db.commit()?;
        self.db.resolve_commits()?;
        Ok(())
    }

    /// Prints the reader-contract problems seen since the last call.
    pub fn report_contract(&mut self) {
        report_contract(&mut self.db, self.reader.name());
    }
}

/// Prints (to stderr) the records a reader produced that broke the reader
/// contract (docs/readers.md) since the last call: skipped ones and values
/// stored with a fallback.
pub fn report_contract(db: &mut UsageDb, reader: &str) {
    for line in db.take_contract().report(reader) {
        eprintln!("{line}");
    }
}

/// Where a database reader stopped (local only, kept in usage.db's meta).
fn cursor_key(reader: &dyn Reader) -> String {
    format!("cursor:{}", reader.name())
}

/// Stores the rows a database reader (e.g. Devin) added since its cursor,
/// or since the start with `from_start` (stored data is deduplicated, so
/// reading again is safe). Returns the number of records.
pub fn pull_database(
    db: &mut UsageDb,
    reader: &dyn Reader,
    source: &dyn DatabaseSource,
    path: &Path,
    from_start: bool,
) -> Result<u64> {
    let key = cursor_key(reader);
    let cursor = if from_start {
        0
    } else {
        db.local_value(&key)?
            .and_then(|v| String::from_utf8(v).ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    let mut records = 0u64;
    let mut failed: Option<anyhow::Error> = None;
    let next = source.read_since(path, cursor, &mut |project, record| {
        if failed.is_none() {
            match db.insert(reader.name(), project, &record) {
                Ok(()) => records += 1,
                Err(e) => failed = Some(e),
            }
        }
    })?;
    if let Some(e) = failed {
        return Err(e.context(format!("storing {} records", reader.name())));
    }
    db.set_local_value(&key, next.to_string().as_bytes())?;
    db.commit()?;
    db.resolve_commits()?;
    report_contract(db, reader.name());
    Ok(records)
}

/// `usage import` for a database reader: everything, from the start.
fn import_database(
    store: &Store,
    reader: &dyn Reader,
    source: &dyn DatabaseSource,
    path: Option<PathBuf>,
) -> Result<()> {
    let path = match path {
        Some(p) => p,
        None => source.path()?,
    };
    if !path.exists() {
        anyhow::bail!(
            "{} not found (is {} installed?)",
            path.display(),
            reader.name()
        );
    }
    let started = Instant::now();
    let mut db = UsageDb::open(&store.usage_db_path())?;
    let records = pull_database(&mut db, reader, source, &path, true)?;
    eprintln!(
        "imported {} -> {records} record(s) in {:.2}s",
        path.display(),
        started.elapsed().as_secs_f64()
    );
    eprintln!("stored in {}", store.usage_db_path().display());
    let items = db.build_work_items(chrono::Utc::now())?;
    if items > 0 {
        eprintln!("journal: {items} work item(s) updated");
    }
    Ok(())
}

pub fn import(store: &Store, reader: Option<&str>, path: Option<PathBuf>) -> Result<()> {
    let reader = readers::find(reader)?;
    if let Some(source) = reader.database() {
        return import_database(store, reader.as_ref(), source, path);
    }
    let wanted = watch_roots(store, reader.as_ref(), path)?;
    let mut roots = Roots::new();
    let found = roots.add(wanted.iter().cloned());
    if found.is_empty() {
        let dirs: Vec<_> = wanted.iter().map(|r| r.dir.display().to_string()).collect();
        anyhow::bail!("cannot read {}: not found", dirs.join(", "));
    }
    let mut ingest = Ingest::open(store, reader.as_ref())?;
    let started = Instant::now();

    let mut files = Vec::new();
    for root in &found {
        eprintln!(
            "[{}] reading {}{}",
            reader.name(),
            root.dir.display(),
            profile_note(root)
        );
        ingest.add_root(root);
        watcher::scan(&root.dir, reader.as_ref(), &mut |p, _| files.push(p));
    }
    files.sort();

    let (mut bytes, mut lines) = (0u64, 0u64);
    let mut buf = Vec::with_capacity(64 * 1024);
    for file in &files {
        let mut input = BufReader::with_capacity(
            256 * 1024,
            File::open(file).with_context(|| format!("opening {}", file.display()))?,
        );
        loop {
            buf.clear();
            let n = input
                .read_until(b'\n', &mut buf)
                .with_context(|| format!("reading {}", file.display()))?;
            if n == 0 {
                break;
            }
            bytes += n as u64;
            // An unterminated last line may still be being written; the
            // watcher picks it up once it is complete.
            let Some(line) = buf.strip_suffix(b"\n") else {
                break;
            };
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if !line.is_empty() {
                lines += 1;
                ingest.line(file, line)?;
            }
        }
        ingest.commit()?;
    }
    ingest.report_contract();

    eprintln!(
        "imported {} file(s), {} line(s), {:.1} MB -> {} record(s) in {:.2}s",
        files.len(),
        lines,
        bytes as f64 / 1e6,
        ingest.records,
        started.elapsed().as_secs_f64()
    );
    eprintln!("stored in {}", store.usage_db_path().display());
    let items = ingest.db.build_work_items(chrono::Utc::now())?;
    if items > 0 {
        eprintln!("journal: {items} work item(s) updated");
    }
    Ok(())
}

/// The folders to read for `reader`: `path` alone when given, else every
/// profile the reader finds plus the ones listed in `<data dir>/watch-dirs`.
pub fn watch_roots(
    store: &Store,
    reader: &dyn Reader,
    path: Option<PathBuf>,
) -> Result<Vec<WatchRoot>> {
    match path {
        Some(dir) => Ok(vec![WatchRoot::new(dir, None)]),
        None => reader.watch_roots(&extra_dirs(store, reader.name())),
    }
}

/// File listing more folders to watch, one `<reader> <folder>` per line.
pub fn watch_dirs_file(store: &Store) -> PathBuf {
    store.data_dir().join("watch-dirs")
}

/// Folders listed for `reader` in [`watch_dirs_file`]. Read on every
/// lookup, so `watch` picks up an edit without a restart.
pub fn extra_dirs(store: &Store, reader: &str) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(watch_dirs_file(store)) else {
        return Vec::new();
    };
    parse_watch_dirs(&text, reader, clioilc_core::home_dir().ok().as_deref())
}

fn parse_watch_dirs(text: &str, reader: &str, home: Option<&Path>) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let (name, dir) = l.split_once(char::is_whitespace)?;
            (name == reader).then(|| dir.trim())
        })
        .map(|dir| match (dir.strip_prefix("~/"), home) {
            (Some(rest), Some(home)) => home.join(rest),
            _ => PathBuf::from(dir),
        })
        .collect()
}

/// ` (profile work)`, or nothing for the default location.
pub fn profile_note(root: &WatchRoot) -> String {
    root.profile
        .as_deref()
        .map(|p| format!(" (profile {p})"))
        .unwrap_or_default()
}

/// `clioilc profiles`: the folders `watch` reads for a reader, by profile.
pub fn profiles(store: &Store, reader: Option<&str>) -> Result<()> {
    let reader = readers::find(reader)?;
    if let Some(source) = reader.database() {
        println!(
            "{}  {}  (database)",
            reader.name(),
            source.path()?.display()
        );
        return Ok(());
    }
    let mut roots = Roots::new();
    for root in watch_roots(store, reader.as_ref(), None)? {
        let label = root.profile.clone().unwrap_or_else(|| "default".into());
        let status = if roots.add([root.clone()]).is_empty() {
            if root.dir.is_dir() {
                "duplicate"
            } else {
                "not found"
            }
        } else {
            "watched"
        };
        println!("{label:<12} {status:<10} {}", root.dir.display());
    }
    eprintln!(
        "more folders: add `{} <folder>` lines to {}",
        reader.name(),
        watch_dirs_file(store).display()
    );
    Ok(())
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum By {
    Model,
    Project,
    Day,
    /// Config profile, e.g. `~/.claude-work` -> `work`
    Profile,
}

pub fn report(store: &Store, by: By) -> Result<()> {
    let db = UsageDb::open(&store.usage_db_path())?;
    let rows = db.report(match by {
        By::Model => GroupBy::Model,
        By::Project => GroupBy::Project,
        By::Day => GroupBy::Day,
        By::Profile => GroupBy::Profile,
    })?;
    if rows.is_empty() {
        eprintln!("no usage recorded yet: run `clioilc usage import` or `clioilc watch`");
        return Ok(());
    }

    let header = [
        "",
        "msgs",
        "errors",
        "input",
        "cache_write",
        "cache_read",
        "output",
        "tools",
        "tool_err",
    ];
    let mut table: Vec<[String; 9]> = vec![header.map(String::from)];
    let mut total = ReportRow {
        key: "TOTAL".into(),
        messages: 0,
        errors: 0,
        usage: Default::default(),
        tool_calls: 0,
        tool_errors: 0,
    };
    for r in &rows {
        total.messages += r.messages;
        total.errors += r.errors;
        total.usage.input += r.usage.input;
        total.usage.cache_write += r.usage.cache_write;
        total.usage.cache_read += r.usage.cache_read;
        total.usage.output += r.usage.output;
        total.tool_calls += r.tool_calls;
        total.tool_errors += r.tool_errors;
        table.push(cells(r));
    }
    if rows.len() > 1 {
        table.push(cells(&total));
    }

    let widths: Vec<usize> = (0..9)
        .map(|c| {
            table
                .iter()
                .map(|row| row[c].chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    for row in &table {
        let mut out = format!("{:<w$}", row[0], w = widths[0]);
        for c in 1..9 {
            out.push_str(&format!("  {:>w$}", row[c], w = widths[c]));
        }
        println!("{}", out.trim_end());
    }

    let pending: Vec<String> = db
        .unsynced()?
        .into_iter()
        .filter(|(_, n)| *n > 0)
        .map(|(table, n)| format!("{table}={n}"))
        .collect();
    if !pending.is_empty() {
        eprintln!("not yet synced: {}", pending.join(" "));
    }
    Ok(())
}

fn cells(r: &ReportRow) -> [String; 9] {
    [
        r.key.clone(),
        thousands(r.messages),
        thousands(r.errors),
        thousands(r.usage.input),
        thousands(r.usage.cache_write),
        thousands(r.usage.cache_read),
        thousands(r.usage.output),
        thousands(r.tool_calls),
        thousands(r.tool_errors),
    ]
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_watch_dirs() {
        let text = "# extra profiles\nclaude ~/work/claude-acme\n\ncodex /x/codex\nclaude   /opt/claude-team \nbogus\n";
        assert_eq!(
            parse_watch_dirs(text, "claude", Some(Path::new("/home/me"))),
            vec![
                PathBuf::from("/home/me/work/claude-acme"),
                PathBuf::from("/opt/claude-team")
            ]
        );
    }
}
