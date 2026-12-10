//! Git commits made by agent tool calls, so the activity timeline can show
//! their hashes. Two sources, both local to this machine:
//!
//! 1. the tool output: `git commit` prints `[main 3c514b0] Subject`;
//! 2. when the output has no hash (`git commit -q`, scripts), the repository
//!    itself: commits whose committer time falls inside the tool call, in the
//!    folders the command ran git in.
//!
//! Commit hashes, subjects and remotes are stored as private data.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;

/// At most this many commits are kept per tool call.
pub const MAX_COMMITS: usize = 20;
/// Longest stored commit subject.
const MAX_SUBJECT: usize = 300;

/// Git subcommands that create commits.
const COMMITTING: &[&str] = &["commit", "merge", "cherry-pick", "revert", "am"];

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    /// Full hash when the repository was found, else as printed (7+ chars).
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub subject: String,
    /// Normalized remote, e.g. `github.com/acme/api` (see [`normalize_remote`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    /// Size of the change, from the repository (`git show --numstat`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insertions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u32>,
    /// The files it changed (at most [`MAX_CHANGED_FILES`], biggest first),
    /// paths relative to the repository.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<FileChange>,
    /// The repository's folder on this machine: `changes` paths are relative
    /// to it, so edits (absolute paths) can be matched to commits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}

/// At most this many changed files are kept per commit (`files` has the total).
pub const MAX_CHANGED_FILES: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    /// None for binary files (git shows no line counts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub insertions: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u32>,
}

/// Files changed, lines added and removed by one commit (binary files
/// count as changed files without lines).
fn numstat(dir: &str, hash: &str) -> Option<(u32, u32, u32, Vec<FileChange>)> {
    let out = git(
        dir,
        &["show", "--numstat", "--format=", "--no-renames", "-z", hash],
    )?;
    let (mut files, mut ins, mut del) = (0u32, 0u32, 0u32);
    let mut changes = Vec::new();
    // -z: `<added>\t<deleted>\t<path>\0`, so paths with tabs or newlines stay whole.
    for entry in out.split('\0') {
        let mut f = entry.trim_start_matches('\n').splitn(3, '\t');
        let (Some(a), Some(d), Some(path)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let (a, d) = (a.parse::<u32>().ok(), d.parse::<u32>().ok());
        files += 1;
        ins = ins.saturating_add(a.unwrap_or(0));
        del = del.saturating_add(d.unwrap_or(0));
        changes.push(FileChange {
            path: path.to_string(),
            insertions: a,
            deletions: d,
        });
    }
    let size = |c: &FileChange| c.insertions.unwrap_or(0) + c.deletions.unwrap_or(0);
    changes.sort_by(|x, y| size(y).cmp(&size(x)).then(x.path.cmp(&y.path)));
    changes.truncate(MAX_CHANGED_FILES);
    Some((files, ins, del, changes))
}

/// Complete a commit with diff statistics (`files`, `insertions`, `deletions`,
/// `changes`) and repository root from `dir`.
pub fn with_stats(mut c: Commit, dir: &str) -> Commit {
    let spec = format!("{}^{{commit}}", c.hash);
    if let Some(full) = git(dir, &["rev-parse", "--verify", "--quiet", &spec]) {
        c.hash = full;
    }
    if let Some((files, ins, del, changes)) = numstat(dir, &c.hash) {
        (c.files, c.insertions, c.deletions) = (Some(files), Some(ins), Some(del));
        c.changes = changes;
        c.root = git(dir, &["rev-parse", "--show-toplevel"]);
    }
    if c.remote.is_none() {
        c.remote = remote_url(dir).and_then(|r| normalize_remote(&r));
    }
    if c.branch.is_none() {
        c.branch = branch_of(dir, &c.hash);
    }
    c
}

/// Commits announced in tool output: lines like `[main 3c514b0] Subject`,
/// `[main (root-commit) 3c514b0] Subject` or `[detached HEAD 3c514b0] Subject`.
pub fn parse_output(text: &str) -> Vec<Commit> {
    let mut out: Vec<Commit> = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.trim_start().strip_prefix('[') else {
            continue;
        };
        let Some((head, subject)) = rest.split_once("] ") else {
            continue;
        };
        let Some((branch, hash)) = head.rsplit_once(' ') else {
            continue;
        };
        if !(7..=40).contains(&hash.len()) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let hash = hash.to_ascii_lowercase();
        let branch = branch.trim_end_matches(" (root-commit)").trim();
        if branch.is_empty() || branch.contains(char::is_whitespace) && branch != "detached HEAD" {
            continue;
        }
        if out.iter().any(|c| c.hash == hash) {
            continue;
        }
        out.push(Commit {
            hash,
            branch: (branch != "detached HEAD").then(|| branch.to_string()),
            subject: cap(subject.trim()),
            remote: None,
            files: None,
            insertions: None,
            deletions: None,
            changes: Vec::new(),
            root: None,
        });
        if out.len() == MAX_COMMITS {
            break;
        }
    }
    out
}

/// Pull/merge request URLs in tool output (`gh pr create`, `glab mr create`).
/// Only numbered ones: `git push` also prints "create a pull request" links
/// (`/pull/new/<branch>`), which are not pull requests yet.
pub fn parse_prs(text: &str) -> Vec<String> {
    use std::sync::OnceLock;
    static PR: OnceLock<regex::Regex> = OnceLock::new();
    let re = PR.get_or_init(|| {
        regex::Regex::new(
            r"https://[A-Za-z0-9.-]+/[A-Za-z0-9._/-]+?/(?:pull|-/merge_requests|pull-requests)/[0-9]+\b",
        )
        .expect("valid regex")
    });
    let mut out: Vec<String> = Vec::new();
    for m in re.find_iter(text) {
        let url = m.as_str().to_string();
        if !out.contains(&url) {
            out.push(url);
        }
        if out.len() == MAX_COMMITS {
            break;
        }
    }
    out
}

/// Folders a shell command creates commits in, following `cd <dir>` and
/// `git -C <dir>` from `cwd`. Empty when the command runs no committing git
/// subcommand. Understands quotes (also across lines), heredocs (commit
/// messages), `( ... )` subshells (a `cd` inside ends at `)`), and gives up
/// on folders it cannot know (`cd $dir`).
pub fn commit_dirs(command: &str, cwd: Option<&str>) -> Vec<String> {
    let mut dir: Option<PathBuf> = cwd.map(PathBuf::from);
    let mut saved: Vec<Option<PathBuf>> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for part in parse_shell(command) {
        match part {
            Part::Open => saved.push(dir.clone()),
            Part::Close => dir = saved.pop().unwrap_or(dir.take()),
            Part::Command(words) => {
                let words: Vec<&str> = words
                    .iter()
                    .map(String::as_str)
                    .skip_while(|w| KEYWORDS.contains(w) || is_assignment(w))
                    .collect();
                match words.first().copied() {
                    Some("cd") => {
                        let target = words.get(1).copied().unwrap_or("~");
                        dir = resolve_dir(dir.as_deref(), target);
                    }
                    Some("pushd") => {
                        saved.push(dir.clone());
                        dir = words.get(1).and_then(|t| resolve_dir(dir.as_deref(), t));
                    }
                    Some("popd") => dir = saved.pop().unwrap_or(dir.take()),
                    Some(w) if w == "git" || w.ends_with("/git") => {
                        if let Some(d) = git_target(&words[1..], dir.as_deref()) {
                            let d = d.to_string_lossy().into_owned();
                            if !out.contains(&d) {
                                out.push(d);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

/// Words that may precede a command without being it.
const KEYWORDS: &[&str] = &[
    "{", "}", "do", "then", "else", "elif", "!", "time", "exec", "command",
];

#[derive(Debug, PartialEq)]
enum Part {
    /// One simple command, quotes removed. A word that came from `$x`,
    /// `` `cmd` `` or `$(cmd)` keeps its `$`/backtick, so it is never
    /// taken for a folder.
    Command(Vec<String>),
    /// `(`: a subshell starts.
    Open,
    /// `)`: it ends.
    Close,
}

/// A small shell tokenizer: enough to follow folders, not to run anything.
fn parse_shell(src: &str) -> Vec<Part> {
    let chars: Vec<char> = src.chars().collect();
    let mut parts = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut has_word = false;
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    fn end_word(cur: &mut String, has: &mut bool, words: &mut Vec<String>) {
        if *has || !cur.is_empty() {
            words.push(std::mem::take(cur));
            *has = false;
        }
    }
    fn end_command(words: &mut Vec<String>, parts: &mut Vec<Part>) {
        if !words.is_empty() {
            parts.push(Part::Command(std::mem::take(words)));
        }
    }
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\\' => {
                // An escaped char; backslash-newline continues the line.
                if let Some(&n) = chars.get(i + 1) {
                    if n != '\n' {
                        cur.push(n);
                    }
                }
                i += 2;
                continue;
            }
            '\'' => {
                has_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '\'' {
                    cur.push(chars[i]);
                    i += 1;
                }
            }
            '"' => {
                has_word = true;
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 1;
                    }
                    cur.push(chars[i]);
                    i += 1;
                }
            }
            '$' if chars.get(i + 1) == Some(&'(') => {
                // $( ... ): kept whole, as an opaque word.
                let mut depth = 0;
                while i < chars.len() {
                    cur.push(chars[i]);
                    if chars[i] == '(' {
                        depth += 1;
                    } else if chars[i] == ')' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    i += 1;
                }
            }
            '`' => {
                cur.push('`');
                i += 1;
                while i < chars.len() && chars[i] != '`' {
                    cur.push(chars[i]);
                    i += 1;
                }
                cur.push('`');
            }
            '#' if cur.is_empty() && !has_word => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '<' if chars.get(i + 1) == Some(&'<') && chars.get(i + 2) != Some(&'<') => {
                end_word(&mut cur, &mut has_word, &mut words);
                i += 2;
                let strip_tabs = chars.get(i) == Some(&'-');
                if strip_tabs {
                    i += 1;
                }
                while chars.get(i).is_some_and(|c| *c == ' ' || *c == '\t') {
                    i += 1;
                }
                let mut delim = String::new();
                while let Some(&d) = chars.get(i) {
                    if d.is_whitespace() || ";&|()<>".contains(d) {
                        break;
                    }
                    if d != '\'' && d != '"' && d != '\\' {
                        delim.push(d);
                    }
                    i += 1;
                }
                if !delim.is_empty() {
                    heredocs.push((delim, strip_tabs));
                }
                continue;
            }
            '\n' => {
                end_word(&mut cur, &mut has_word, &mut words);
                end_command(&mut words, &mut parts);
                // Heredoc bodies start on the next line: skip them.
                for (delim, strip_tabs) in std::mem::take(&mut heredocs) {
                    loop {
                        // The body may run to the end of the text.
                        let start = (i + 1).min(chars.len());
                        let mut j = start;
                        while j < chars.len() && chars[j] != '\n' {
                            j += 1;
                        }
                        let line: String = chars[start..j].iter().collect();
                        i = j;
                        let line = if strip_tabs {
                            line.trim_start_matches('\t')
                        } else {
                            line.as_str()
                        };
                        if line == delim || j >= chars.len() {
                            break;
                        }
                    }
                }
            }
            ';' | '&' | '|' => {
                end_word(&mut cur, &mut has_word, &mut words);
                end_command(&mut words, &mut parts);
            }
            '(' if cur.is_empty()
                && !has_word
                && words.iter().all(|w| KEYWORDS.contains(&w.as_str())) =>
            {
                words.clear();
                parts.push(Part::Open);
            }
            ')' => {
                end_word(&mut cur, &mut has_word, &mut words);
                end_command(&mut words, &mut parts);
                parts.push(Part::Close);
            }
            c if c.is_whitespace() => end_word(&mut cur, &mut has_word, &mut words),
            c => cur.push(c),
        }
        i += 1;
    }
    end_word(&mut cur, &mut has_word, &mut words);
    end_command(&mut words, &mut parts);
    parts
}

/// For `git [-C dir] [-c k=v] <subcommand> ...`: the folder, when the
/// subcommand creates commits.
fn git_target(args: &[&str], dir: Option<&Path>) -> Option<PathBuf> {
    let mut dir = dir.map(Path::to_path_buf);
    let mut i = 0;
    while let Some(a) = args.get(i) {
        match *a {
            "-C" => {
                dir = resolve_dir(dir.as_deref(), args.get(i + 1)?);
                i += 2;
            }
            "-c" | "--git-dir" | "--work-tree" | "--namespace" => i += 2,
            a if a.starts_with('-') => i += 1,
            sub => return COMMITTING.contains(&sub).then_some(dir).flatten(),
        }
    }
    None
}

fn resolve_dir(base: Option<&Path>, target: &str) -> Option<PathBuf> {
    // Variables, command output, `cd -`: unknown here.
    if target.is_empty() || target == "-" || target.contains(['$', '`', '*', '?']) {
        return None;
    }
    let target = target.trim_end_matches('/');
    let path = if target == "~" || target.starts_with("~/") {
        crate::home_dir()
            .ok()?
            .join(target.trim_start_matches('~').trim_start_matches('/'))
    } else if Path::new(target).is_absolute() {
        PathBuf::from(target)
    } else {
        base?.join(target)
    };
    // Lexical cleanup of `.` and `..` (the folder may not exist any more).
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                clean.pop();
            }
            p => clean.push(p),
        }
    }
    Some(clean)
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn cap(subject: &str) -> String {
    match subject.char_indices().nth(MAX_SUBJECT) {
        None => subject.to_string(),
        Some((cut, _)) => format!("{}…", &subject[..cut]),
    }
}

// --- the repository ---------------------------------------------------------------

fn git(dir: &str, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The folder's git remote URL: `origin`, else the first one.
pub fn remote_url(dir: &str) -> Option<String> {
    let remotes = git(dir, &["remote"])?;
    let name = remotes
        .lines()
        .find(|r| *r == "origin")
        .or_else(|| remotes.lines().next())?;
    git(dir, &["remote", "get-url", name])
}

/// The commits a tool call made, completed from the repositories in `dirs`:
/// hashes printed by the tool become full hashes; with none printed, the
/// commits whose committer time is within `[from, to]` (unix seconds: the
/// tool call was sent, its result logged) are taken. No slack: the next tool
/// call often starts within a second, and the clock is this machine's. Commits of repositories that are gone stay
/// as printed.
pub fn resolve(printed: &[Commit], dirs: &[String], from: i64, to: i64) -> Vec<Commit> {
    let repos: Vec<(&String, Option<String>)> = dirs
        .iter()
        .filter(|d| git(d, &["rev-parse", "--git-dir"]).is_some())
        .map(|d| (d, remote_url(d).and_then(|r| normalize_remote(&r))))
        .collect();
    if !printed.is_empty() {
        return printed
            .iter()
            .map(|c| {
                for (dir, remote) in &repos {
                    let spec = format!("{}^{{commit}}", c.hash);
                    if let Some(full) = git(dir, &["rev-parse", "--verify", "--quiet", &spec]) {
                        let c = Commit {
                            hash: full,
                            remote: remote.clone(),
                            ..c.clone()
                        };
                        return with_stats(c, dir);
                    }
                }
                c.clone()
            })
            .collect();
    }
    let mut out: Vec<Commit> = Vec::new();
    for (dir, remote) in &repos {
        let since = format!("--since=@{}", from - 5);
        let Some(log) = git(
            dir,
            &[
                "log",
                "--all",
                "--reflog",
                &since,
                "--format=%H%x1f%ct%x1f%s",
            ],
        ) else {
            continue;
        };
        for line in log.lines() {
            let mut f = line.splitn(3, '\u{1f}');
            let (Some(hash), Some(ct), Some(subject)) = (f.next(), f.next(), f.next()) else {
                continue;
            };
            let Ok(ct) = ct.parse::<i64>() else { continue };
            if ct < from || ct > to || out.iter().any(|c| c.hash == hash) {
                continue;
            }
            let c = Commit {
                hash: hash.to_string(),
                branch: branch_of(dir, hash),
                subject: cap(subject),
                remote: remote.clone(),
                files: None,
                insertions: None,
                deletions: None,
                changes: Vec::new(),
                root: None,
            };
            out.push(with_stats(c, dir));
        }
    }
    // Oldest first, as they were made.
    out.reverse();
    out.truncate(MAX_COMMITS);
    out
}

/// The local branch a commit is on (`main~2` -> `main`), if any.
fn branch_of(dir: &str, hash: &str) -> Option<String> {
    let name = git(
        dir,
        &[
            "name-rev",
            "--name-only",
            "--no-undefined",
            "--refs=refs/heads/*",
            hash,
        ],
    )?;
    let name = name.split(['~', '^']).next()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// A git remote in one comparable form, e.g. `git@github.com:Acme/API.git`
/// -> `github.com/acme/api`. Same rules as the backend's
/// apps/workspaces/git.py (see GIT_REMOTE_CASES in both test suites).
pub fn normalize_remote(raw: &str) -> Option<String> {
    let s = raw.trim();
    let (host, path) = if let Some(i) = s.find("://") {
        let scheme = &s[..i];
        let mut chars = scheme.chars();
        if !chars.next()?.is_ascii_alphabetic()
            || !chars.all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
        {
            return None;
        }
        let (authority, path) = s[i + 3..].split_once('/')?;
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        (host_port.split(':').next()?, path)
    } else {
        // scp-like: [user@]host:path
        let (before, path) = s.split_once(':')?;
        let host = match before.rsplit_once('@') {
            Some((user, host)) if !user.is_empty() && !user.contains('/') => host,
            Some(_) => return None,
            None => before,
        };
        if host.contains('/') || path.starts_with('/') {
            return None;
        }
        (host, path)
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).trim_matches('/');
    let out = format!("{host}/{path}").to_lowercase();
    let (h, rest) = out.split_once('/')?;
    let host_ok = !h.is_empty()
        && h.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-');
    let path_ok = rest
        .split('/')
        .all(|seg| !seg.is_empty() && !seg.chars().any(char::is_whitespace));
    (host_ok && path_ok).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heredoc_body_running_to_the_end_does_not_panic() {
        // The first body takes the rest of the text; the second has none.
        for cmd in [
            "cat <<A <<B\nA\n",
            "cat <<A <<B\nx",
            "cat <<A\n",
            "cat <<A <<B\n",
        ] {
            let _ = commit_dirs(cmd, None);
        }
    }

    #[test]
    fn reads_commit_lines_from_output() {
        let out = "warning: x\n[main 3c514b0] Fix login\n 2 files changed\n\
                   [main (root-commit) ABCDEF1] First\n[detached HEAD 1234567] Detached\n\
                   [not a commit] nope\n[main zzzzzzz] bad hash\n[main 3c514b0] Fix login";
        let got = parse_output(out);
        let short: Vec<_> = got
            .iter()
            .map(|c| (c.hash.as_str(), c.branch.as_deref(), c.subject.as_str()))
            .collect();
        assert_eq!(
            short,
            vec![
                ("3c514b0", Some("main"), "Fix login"),
                ("abcdef1", Some("main"), "First"),
                ("1234567", None, "Detached"),
            ]
        );
    }

    #[test]
    fn reads_pull_request_urls() {
        let out = "remote: Create a pull request for 'x' on GitHub by visiting:\n\
                   remote:   https://github.com/acme/pay/pull/new/x\n\
                   https://github.com/acme/pay/pull/42\n\
                   see https://gitlab.com/g/sub/repo/-/merge_requests/7.\n\
                   https://gitlab.com/g/repo/-/merge_requests/new?merge_request%5Bsource_branch%5D=x\n\
                   https://bitbucket.org/acme/pay/pull-requests/3 and again https://github.com/acme/pay/pull/42";
        assert_eq!(
            parse_prs(out),
            vec![
                "https://github.com/acme/pay/pull/42",
                "https://gitlab.com/g/sub/repo/-/merge_requests/7",
                "https://bitbucket.org/acme/pay/pull-requests/3",
            ]
        );
    }

    #[test]
    fn finds_the_folders_commits_are_made_in() {
        let cwd = Some("/w/clioilc");
        assert_eq!(commit_dirs("ls -la", cwd), Vec::<String>::new());
        assert_eq!(
            commit_dirs("git status && git log", cwd),
            Vec::<String>::new()
        );
        assert_eq!(commit_dirs("git commit -qm x", cwd), vec!["/w/clioilc"]);
        assert_eq!(
            commit_dirs("cd backend && git add -A && git commit -q -F - <<'EOF'\ncd nowhere\ngit commit body\nEOF\ncd ../tracker && git -c a=b commit -m y; git -C ../frontend merge dev", cwd),
            vec!["/w/clioilc/backend", "/w/clioilc/tracker", "/w/clioilc/frontend"]
        );
        assert_eq!(
            commit_dirs(
                "(cd /abs/repo && GIT_EDITOR=true git cherry-pick abc)",
                None
            ),
            vec!["/abs/repo"]
        );
        assert_eq!(
            commit_dirs("cd \"my repo\" && git revert HEAD", cwd),
            vec!["/w/clioilc/my repo"]
        );
        // Subshells end their cd; quoted messages may span lines.
        let cmd = "cd /w/clioilc; T=\"\n\nCo-Authored-By: x\"\n\
                   (cd backend && git commit -qm \"Title\nbody (with parens)\n$T\" && git push; git log -1)\n\
                   (cd tracker && git commit -qm \"Two$T\")";
        assert_eq!(
            commit_dirs(cmd, Some("/w/clioilc/frontend")),
            vec!["/w/clioilc/backend", "/w/clioilc/tracker"]
        );
        // Unknown folders are skipped, not guessed.
        assert_eq!(
            commit_dirs(
                "for r in a b; do (cd $r; git commit -qm x); done; git -C $(pwd)/x commit",
                cwd
            ),
            Vec::<String>::new()
        );
        // Line continuation, comments, pushd/popd.
        assert_eq!(
            commit_dirs(
                "# commit it\npushd api && git \\\n  commit -m 'x'; popd\ngit merge dev",
                cwd
            ),
            vec!["/w/clioilc/api", "/w/clioilc"]
        );
        // Relative folders without a known cwd cannot be placed.
        assert_eq!(commit_dirs("git commit -m x", None), Vec::<String>::new());
        assert_eq!(
            commit_dirs("echo 'git commit' | cat", cwd),
            Vec::<String>::new()
        );
    }

    #[test]
    fn finds_commits_in_the_repository() {
        let dir = std::env::temp_dir().join(format!("clioilc-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_string_lossy().to_string();
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(&d)
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["remote", "add", "origin", "git@github.com:Acme/Pay.git"]);
        let now = chrono::Utc::now().timestamp();
        run(&["commit", "-q", "--allow-empty", "-m", "First one"]);
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-q", "-m", "Second one"]);
        let head = git(&d, &["rev-parse", "HEAD"]).unwrap();

        // -q printed nothing: found by time, oldest first, with branch and remote.
        let later = chrono::Utc::now().timestamp();
        let found = resolve(&[], std::slice::from_ref(&d), now, later);
        let subjects: Vec<_> = found.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(subjects, vec!["First one", "Second one"]);
        assert_eq!(found[1].hash, head);
        assert_eq!(found[1].branch.as_deref(), Some("main"));
        assert_eq!(found[1].remote.as_deref(), Some("github.com/acme/pay"));
        assert!(found[1]
            .root
            .as_deref()
            .is_some_and(|r| r.ends_with(&format!("clioilc-git-{}", std::process::id()))));
        assert_eq!(
            found[1].changes,
            vec![FileChange {
                path: "a.txt".into(),
                insertions: Some(2),
                deletions: Some(0)
            }]
        );
        assert_eq!(
            (found[1].files, found[1].insertions, found[1].deletions),
            (Some(1), Some(2), Some(0))
        );
        // Outside the window: nothing.
        assert!(resolve(&[], std::slice::from_ref(&d), now - 600, now - 300).is_empty());

        // A printed short hash becomes the full one.
        let printed = parse_output(&format!("[main {}] Second one", &head[..7]));
        let full = resolve(&printed, std::slice::from_ref(&d), 0, 0);
        assert_eq!(full[0].hash, head);
        assert_eq!(full[0].remote.as_deref(), Some("github.com/acme/pay"));
        // Repository gone: kept as printed.
        let gone = resolve(&printed, &["/nonexistent/clioilc".into()], 0, 0);
        assert_eq!(gone, printed);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
