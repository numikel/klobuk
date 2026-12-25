//! What one flow looks like from outside the program, step by step, with everything that differs
//! between two runs replaced by a fixed mark, and the comparison with the recorded text.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use klobuk_core::*;
use klobuk_runtime::fake::LogEntry;
use klobuk_runtime::FakeRuntime;
use klobuk_store::SqliteStore;
use serde_json::Value;

/// Set to `1` to write the records instead of comparing with them.
pub const BLESS: &str = "KLOBUK_BLESS";

/// The calls of the terminal that only look. How often a look is repeated depends on time, so repeats
/// in a row are recorded once; a loop that runs freely also makes as many of them as it has ticks, so a
/// step recorded after one leaves them out.
const LOOKS: &[&str] = &["health", "info", "read", "read_visible", "command_lines", "wait"];

pub struct Recorder {
    root: PathBuf,
    /// Spellings of paths that differ between runs and machines, longest first, with their marks.
    paths: Vec<(String, &'static str)>,
    names: HashMap<String, String>,
    counts: BTreeMap<&'static str, usize>,
    events: u64,
    calls: usize,
    comments: BTreeMap<i64, bool>,
    out: String,
}

impl Recorder {
    /// `root` is the repository, `others` further directories of the test with their marks.
    pub fn new(root: &Path, exe: &Path, others: &[(&Path, &'static str)]) -> Recorder {
        let mut paths = Vec::new();
        let mut add = |p: &Path, mark: &'static str| {
            let canonical = std::fs::canonicalize(p).ok();
            for p in [Some(p.to_path_buf()), canonical].into_iter().flatten() {
                let s = p.to_string_lossy().into_owned();
                let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
                for s in [s.clone(), s.replace('\\', "/")] {
                    // as written inside a JSON string
                    paths.push((s.replace('\\', "\\\\"), mark));
                    paths.push((s, mark));
                }
            }
        };
        add(root, "<repo>");
        add(exe, "<klobuk>");
        if let Some(dir) = exe.parent() {
            add(dir, "<bin>");
        }
        for (p, mark) in others {
            add(p, mark);
        }
        paths.sort_by_key(|(s, _)| std::cmp::Reverse(s.len()));
        paths.dedup();
        Recorder {
            root: root.to_path_buf(),
            paths,
            names: HashMap::new(),
            counts: BTreeMap::new(),
            events: 0,
            calls: 0,
            comments: BTreeMap::new(),
            out: String::new(),
        }
    }

    fn store(&self) -> SqliteStore {
        SqliteStore::open(&self.root.join(".factory/factory.db")).unwrap()
    }

    fn log(&self) -> Vec<LogEntry> {
        FakeRuntime::new(self.root.join(".factory/fake-runtime.json")).log()
    }

    /// Records what happened since the step before.
    pub fn step(&mut self, what: &str) {
        self.record(what, false);
    }

    /// Like [`Recorder::step`] for a stretch a freely running loop made: without its looks.
    pub fn step_of_a_running_loop(&mut self, what: &str) {
        self.record(what, true);
    }

    /// Leaves out what the test itself did to the terminal since the step before.
    pub fn skip_calls(&mut self) {
        self.calls = self.log().len();
    }

    /// Adds text the test saw from outside: what a hook answered, a file the agent is sent to.
    pub fn note(&mut self, title: &str, text: &str) {
        let text = self.fixed(text.trim_end());
        writeln!(self.out, "-- {title}").unwrap();
        for line in text.lines() {
            writeln!(self.out, "   | {}", line.trim_end()).unwrap();
        }
    }

    fn record(&mut self, what: &str, looks_left_out: bool) {
        let store = self.store();
        let mut s = format!("\n== {what}\n");

        for e in store.events_since(self.events, 100_000).unwrap() {
            self.events = e.seq;
            writeln!(
                s,
                "event {} issue={} run={} actor={} {}",
                e.kind,
                e.issue_id.map_or("-".to_string(), |i| i.to_string()),
                e.run_id.as_deref().unwrap_or("-"),
                e.actor.as_deref().unwrap_or("-"),
                timed(&e.payload)
            )
            .unwrap();
        }

        for r in store.runs(None, false).unwrap() {
            writeln!(
                s,
                "run {} issue={} attempt={} state={} workspace={} pane={} exit_reason={:?}",
                r.id,
                r.issue_id,
                r.attempt,
                r.state,
                r.workspace_id.as_deref().unwrap_or("-"),
                r.pane_id.as_deref().unwrap_or("-"),
                r.exit_reason.as_deref().unwrap_or("-"),
            )
            .unwrap();
        }

        for issue in store.list_issues(&IssueFilter::default()).unwrap() {
            writeln!(
                s,
                "issue {} status={} scope={}",
                issue.id,
                issue.status,
                issue.file_scope.join(",")
            )
            .unwrap();
            for c in store.comments(&issue.id).unwrap() {
                let resolved = c.resolved_at.is_some();
                match self.comments.insert(c.id, resolved) {
                    None => {
                        writeln!(
                            s,
                            "comment #{} on {} by {} {} to {} reply_to={:?} resolved={resolved}",
                            c.id, c.issue_id, c.author, c.kind, c.to_lane, c.reply_to
                        )
                        .unwrap();
                        for line in c.body.lines() {
                            writeln!(s, "   | {}", line.trim_end()).unwrap();
                        }
                    }
                    Some(before) if before != resolved => {
                        writeln!(s, "comment #{} resolved={resolved}", c.id).unwrap();
                    }
                    Some(_) => {}
                }
            }
        }

        for m in store.merge_queue().unwrap() {
            writeln!(
                s,
                "merge #{} issue={} state={} error={:?}",
                m.id,
                m.issue_id,
                m.state,
                m.last_error.as_deref().unwrap_or("-")
            )
            .unwrap();
        }

        let log = self.log();
        let mut before: Option<&LogEntry> = None;
        for e in log.iter().skip(self.calls) {
            let look = LOOKS.contains(&e.op.as_str());
            // a start is asked again while the shell of the new pane is not ready
            let asked_again = (look || e.op == "start_agent") && before == Some(e);
            if (look && looks_left_out) || asked_again {
                continue;
            }
            before = Some(e);
            writeln!(s, "call {} {}", e.op, e.args).unwrap();
        }
        self.calls = log.len();

        let s = self.fixed(&s);
        self.out.push_str(&s);
    }

    /// `text` with paths, ids, hashes and times replaced by their marks.
    fn fixed(&mut self, text: &str) -> String {
        let mut text = text.replace("\r\n", "\n");
        for (path, mark) in &self.paths {
            text = text.replace(path.as_str(), mark);
        }
        let text = text.replace("klobuk.exe", "klobuk");
        let text = forward_slashes_in_paths(&text);
        let text = self.marked(&text);
        clocks(&text)
    }

    fn mark(&mut self, kind: &'static str, raw: &str) -> String {
        if let Some(known) = self.names.get(raw) {
            return known.clone();
        }
        let n = self.counts.entry(kind).or_insert(0);
        *n += 1;
        let mark = format!("<{kind}{n}>");
        self.names.insert(raw.to_string(), mark.clone());
        mark
    }

    /// Replaces times, session ids, run ids and git hashes, numbered in the order they appear.
    fn marked(&mut self, text: &str) -> String {
        let objects = objects(&self.root);
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        while i < chars.len() {
            let starts_token = i == 0 || !chars[i - 1].is_ascii_alphanumeric();
            if starts_token {
                if let Some(n) = rfc3339_len(&chars[i..]) {
                    out.push_str("<time>");
                    i += n;
                    continue;
                }
                if let Some(n) = uuid_len(&chars[i..]) {
                    let raw: String = chars[i..i + n].iter().collect();
                    out.push_str(&self.mark("session", &raw));
                    i += n;
                    continue;
                }
                let n = chars[i..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .count();
                if n > 0 {
                    let raw: String = chars[i..i + n].iter().collect();
                    if is_ulid(&raw) {
                        out.push_str(&self.mark("run", &raw));
                    } else if is_hash(&raw, &objects) {
                        out.push_str(&self.mark("hash", &raw));
                    } else {
                        out.push_str(&raw);
                    }
                    i += n;
                    continue;
                }
            }
            out.push(chars[i]);
            i += 1;
        }
        out
    }

    /// Compares the record with `dir/<name>.txt`, or writes it there with [`BLESS`] set.
    #[track_caller]
    pub fn check(&self, dir: &Path, name: &str) {
        let path = dir.join(format!("{name}.txt"));
        if std::env::var(BLESS).is_ok_and(|v| v == "1") {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(&path, &self.out).unwrap();
            return;
        }
        let want = std::fs::read_to_string(&path)
            .unwrap_or_else(|_| panic!("no record `{name}.txt`; write it with {BLESS}=1"))
            .replace("\r\n", "\n");
        if want == self.out {
            return;
        }
        let (got, want): (Vec<&str>, Vec<&str>) = (self.out.lines().collect(), want.lines().collect());
        let at = (0..got.len().max(want.len()))
            .find(|&i| got.get(i) != want.get(i))
            .unwrap_or(0);
        let around = |lines: &[&str]| lines[at.saturating_sub(3)..lines.len().min(at + 4)].join("\n");
        panic!(
            "`{name}` differs from its record at line {}\n--- recorded\n{}\n--- now\n{}\n\
             (when the change is meant: {BLESS}=1, then read the diff of the record)",
            at + 1,
            around(&want),
            around(&got)
        );
    }
}

/// The payload with every measured duration and process id replaced.
fn timed(v: &Value) -> Value {
    match v {
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                let measured = v.is_number() && (k == "duration_ms" || k == "seconds" || k == "duration_s");
                let v = if measured {
                    Value::from("<duration>")
                } else if v.is_number() && k == "pid" {
                    Value::from("<pid>")
                } else {
                    timed(v)
                };
                (k.clone(), v)
            })
            .collect::<serde_json::Map<_, _>>()
            .into(),
        Value::Array(a) => a.iter().map(timed).collect::<Vec<_>>().into(),
        other => other.clone(),
    }
}

/// `<repo>\.worktrees\asf-1`, also as written in JSON, reads the same as on Linux.
fn forward_slashes_in_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = ["<repo>", "<bin>", "<tmp>"]
        .iter()
        .filter_map(|m| rest.find(m).map(|i| i + m.len()))
        .min()
    {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest
            .find(|c: char| !(c.is_alphanumeric() || "\\/._-".contains(c)))
            .unwrap_or(rest.len());
        out.push_str(&rest[..end].replace("\\\\", "/").replace('\\', "/"));
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

fn digits(c: &[char], at: usize, n: usize) -> bool {
    c.len() >= at + n && c[at..at + n].iter().all(char::is_ascii_digit)
}

/// The length of the RFC 3339 time that `c` starts with.
fn rfc3339_len(c: &[char]) -> Option<usize> {
    let is = |i: usize, ch: char| c.get(i) == Some(&ch);
    let date = digits(c, 0, 4) && is(4, '-') && digits(c, 5, 2) && is(7, '-') && digits(c, 8, 2);
    let time = is(10, 'T') && digits(c, 11, 2) && is(13, ':') && digits(c, 14, 2) && is(16, ':');
    if !(date && time && digits(c, 17, 2)) {
        return None;
    }
    let mut n = 19;
    if is(n, '.') {
        n += 1;
        while c.get(n).is_some_and(char::is_ascii_digit) {
            n += 1;
        }
    }
    if is(n, 'Z') {
        n += 1;
    } else if (is(n, '+') || is(n, '-')) && digits(c, n + 1, 2) {
        n += 6;
    }
    Some(n)
}

fn uuid_len(c: &[char]) -> Option<usize> {
    let ok = c.len() >= 36
        && c[..36].iter().enumerate().all(|(i, ch)| match i {
            8 | 13 | 18 | 23 => *ch == '-',
            _ => ch.is_ascii_hexdigit(),
        });
    ok.then_some(36)
}

fn is_ulid(s: &str) -> bool {
    s.len() == 26 && s.starts_with('0') && s.chars().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase())
}

/// A full or shortened hash of one of the `objects` of the repository, or a full hash of anything else
/// (a patch fingerprint).
fn is_hash(s: &str, objects: &[String]) -> bool {
    let hex = s.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    hex && (matches!(s.len(), 40 | 64) || s.len() >= 7 && objects.iter().any(|o| o.starts_with(s)))
}

/// Local clock times (`15:47`, `12-31 15:47`) as texts about a usage limit carry them.
fn clocks(text: &str) -> String {
    ["continues ", "resumes at "]
        .iter()
        .fold(text.to_string(), |text, lead| clock_after(&text, lead))
}

fn clock_after(text: &str, lead: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(lead).map(|i| i + lead.len()) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let n = rest
            .find(|c: char| !(c.is_ascii_digit() || ":- ".contains(c)))
            .unwrap_or(rest.len());
        let n = rest[..n].trim_end_matches([' ', '-', ':']).len();
        if n > 0 {
            out.push_str("<clock>");
            rest = &rest[n..];
        }
    }
    out.push_str(rest);
    out
}

/// Every object of the repository at `root`, as git names them.
fn objects(root: &Path) -> Vec<String> {
    let out = std::process::Command::new("git")
        .args(["cat-file", "--batch-all-objects", "--batch-check=%(objectname)"])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(out.status.success(), "a git call failed");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}
