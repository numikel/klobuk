//! The kinds of events are read from the sources of the workspace, so that a new one cannot be
//! written without its list of fields.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use klobuk_core::{Event, StoreError};
use serde_json::json;

use super::events::{line, EventLog, Source, ALLOWED};
use super::*;

/// Where the kind of a `NewEvent` is a variable: the file, how many such places it has, the helpers
/// that take the kind and the constants the variable is set from.
#[rustfmt::skip]
const VARIABLE: &[(&str, usize, &[&str], &[&str])] = &[
    ("klobuk/src/worker.rs", 1, &["record_workspace"], &[]),
    ("klobuk/src/worker/recover.rs", 2, &["limit_event", "api_event"], &[]),
    ("klobuk/src/worker/resume.rs", 1, &["run_event"], &[]),
    ("klobuk/src/worker/submit.rs", 1, &["prompt_event"], &[]),
    ("klobuk/src/commands/merge.rs", 1, &[], &["CLEANED", "CLEAN_REFUSED"]),
    ("klobuk/src/commands/remind.rs", 1, &[], &["LIMITS_PAUSED", "LIMITS_RESUMED"]),
    ("klobuk-store/src/lib.rs", 1, &["event"], &[]),
    ("klobuk-store/src/runs.rs", 1, &["event"], &[]),
];

/// Constants that look like a kind of event and are a key of the config or the name of a file.
const NOT_KINDS: &[&str] = &[
    "config.toml",
    "gate.max_rounds",
    "limits.json",
    "merge.gate_max_rounds",
];

/// The sources of the workspace without their tests, by path under `crates/`.
fn sources() -> Vec<(String, String)> {
    let crates: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&crates)
        .unwrap()
        .map(|c| c.unwrap().path().join("src"))
        .collect();
    let mut found = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if name == "tests" || name == "tests.rs" || name == "telemetry" {
                continue;
            }
            if path.is_dir() {
                dirs.push(path);
            } else if name.ends_with(".rs") {
                let text = std::fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
                let code = without_test_modules(&text);
                let code: Vec<&str> = code
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("//"))
                    .collect();
                let relative = path
                    .strip_prefix(&crates)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                found.push((relative, code.join("\n")));
            }
        }
    }
    found
}

/// `text` without its inline test modules; a file may have code after one.
fn without_test_modules(text: &str) -> String {
    let mut parts = text.split("#[cfg(test)]\nmod ");
    let mut code = parts.next().unwrap().to_string();
    for part in parts {
        let (declaration, after) = part.split_once('\n').unwrap_or((part, ""));
        if declaration.ends_with(';') {
            code.push_str(after);
        } else if let Some((_, after)) = after.split_once("\n}\n") {
            code.push_str(after);
        }
    }
    code
}

/// The string literals and the `UPPER_CASE` names of `code`, in order.
fn names(code: &str) -> Vec<(bool, &str)> {
    let mut found = Vec::new();
    let mut rest = code;
    while let Some(start) =
        rest.find(|c: char| c == '"' || c.is_ascii_uppercase() || c.is_ascii_lowercase() || c == '_')
    {
        rest = &rest[start..];
        if let Some(literal) = rest.strip_prefix('"') {
            let end = literal.find('"').unwrap_or(literal.len());
            found.push((true, &literal[..end]));
            rest = literal.get(end + 1..).unwrap_or_default();
        } else {
            let end = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .unwrap_or(rest.len());
            let word = &rest[..end];
            if word.len() > 1 && word.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
                found.push((false, word));
            }
            rest = &rest[end..];
        }
    }
    found
}

/// The `&str` constants by name, then by file: two files may use one name for different values.
fn constants(sources: &[(String, String)]) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut found: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (file, code) in sources {
        for declared in code.split("const ").skip(1) {
            let Some((name, rest)) = declared.split_once(": &str = \"") else {
                continue;
            };
            if name.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
                let value = rest.split('"').next().unwrap();
                found
                    .entry(name.to_string())
                    .or_default()
                    .insert(file.clone(), value.to_string());
            }
        }
    }
    found
}

/// Every kind the sources can write.
fn kinds_in_the_code() -> BTreeSet<String> {
    let sources = sources();
    let constants = constants(&sources);
    // the constant of the file itself, else the only value the other files give that name
    let resolve = |file: &str, (literal, name): (bool, &str)| -> String {
        if literal {
            return name.to_string();
        }
        let by_file = constants
            .get(name)
            .unwrap_or_else(|| panic!("no constant `{name}`"));
        if let Some(own) = by_file.get(file) {
            return own.clone();
        }
        let values: BTreeSet<&String> = by_file.values().collect();
        assert_eq!(
            values.len(),
            1,
            "{file}: `{name}` has several values: {by_file:?}"
        );
        values.into_iter().next().unwrap().clone()
    };
    let mut kinds = BTreeSet::new();
    let mut inserts = 0;
    for (file, code) in &sources {
        inserts += code.matches("INSERT INTO events").count();
        let mut variables = 0;
        for (at, _) in code.match_indices("NewEvent {") {
            let before = code[..at].trim_end();
            if before.ends_with("struct") || before.ends_with("->") {
                continue;
            }
            let after = &code[at..];
            let expr = after.split_once("kind:").unwrap().1.split(',').next().unwrap();
            let named = names(expr);
            if named.is_empty() {
                variables += 1;
            }
            kinds.extend(named.into_iter().map(|n| resolve(file, n)));
        }
        let known = VARIABLE.iter().find(|(f, ..)| f == file);
        assert_eq!(
            variables,
            known.map_or(0, |k| k.1),
            "{file}: the places where the kind of an event is a variable changed; say in VARIABLE where its values come from"
        );
        let Some((_, _, helpers, set_from)) = known else {
            continue;
        };
        kinds.extend(set_from.iter().map(|name| resolve(file, (false, name))));
        for helper in *helpers {
            for (at, _) in code.match_indices(&format!("{helper}(")) {
                let before = &code[..at];
                let part_of_a_name = before.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
                if part_of_a_name || before.ends_with("fn ") {
                    continue;
                }
                let arguments = code[at + helper.len() + 1..].split(';').next().unwrap();
                let first = names(arguments).into_iter().next();
                kinds.insert(resolve(
                    file,
                    first.unwrap_or_else(|| panic!("{file}: a call of `{helper}` names no kind")),
                ));
            }
        }
    }
    assert_eq!(inserts, 1, "events are written in one place");
    // a kind that is only ever passed along is still a constant in the namespace of the events
    let namespaces: BTreeSet<&str> = ALLOWED.iter().filter_map(|a| a.0.split('.').next()).collect();
    for value in constants.values().flat_map(BTreeMap::values) {
        let dotted = value
            .split_once('.')
            .filter(|(space, _)| namespaces.contains(space));
        if dotted.is_some_and(|(_, rest)| rest.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
            && !NOT_KINDS.contains(&value.as_str())
        {
            kinds.insert(value.clone());
        }
    }
    kinds
}

#[test]
fn every_kind_the_code_writes_has_its_list_of_fields() {
    let written = kinds_in_the_code();
    let listed: BTreeSet<String> = ALLOWED.iter().map(|a| a.0.to_string()).collect();
    assert_eq!(listed.len(), ALLOWED.len(), "a kind is listed twice");
    let missing: Vec<_> = written.difference(&listed).collect();
    assert!(missing.is_empty(), "add these kinds to ALLOWED: {missing:?}");
    let stale: Vec<_> = listed.difference(&written).collect();
    assert!(stale.is_empty(), "nothing writes these kinds: {stale:?}");
}

#[test]
fn a_state_that_is_bad_news_raises_the_level() {
    let event = |kind: &str, to: &str| Event {
        seq: 7,
        ts: "2026-01-15T14:03:07Z".into(),
        kind: kind.into(),
        issue_id: None,
        run_id: None,
        actor: None,
        payload: json!({ "to": to, "reason": "a text" }),
    };
    assert_eq!(line(&event("run.state", "failed"))["level"], "error");
    assert_eq!(line(&event("run.state", "stalled"))["level"], "warn");
    assert_eq!(line(&event("merge.state", "merged"))["level"], "info");
    assert_eq!(
        line(&event("run.state", "working")),
        json!({
            "time": "2026-01-15T14:03:07Z", "level": "info", "kind": "run.state",
            "seq": 7, "fields": { "to": "working" }
        })
    );
}

#[test]
fn every_line_of_a_text_starts_with_the_time() {
    assert_eq!(stamped("T", "one\ntwo"), "T one\nT two");
}

/// Events numbered from 1; the read numbered `fails` (from 1) does not succeed.
struct Flaky {
    events: u64,
    reads: Cell<u32>,
    fails: Cell<u32>,
}

impl Flaky {
    fn new(events: u64) -> Flaky {
        Flaky {
            events,
            reads: Cell::new(0),
            fails: Cell::new(0),
        }
    }

    fn fail_read(&self, ahead: u32) {
        self.fails.set(self.reads.get() + ahead);
    }
}

impl Source for Flaky {
    fn since(&self, seq: u64, limit: usize) -> Result<Vec<Event>, StoreError> {
        self.reads.set(self.reads.get() + 1);
        if self.reads.get() == self.fails.get() {
            return Err(StoreError::Backend("busy".into()));
        }
        Ok((seq + 1..=self.events)
            .take(limit)
            .map(|seq| Event {
                seq,
                ts: "2026-01-15T14:03:07Z".into(),
                kind: "made.up".into(),
                issue_id: None,
                run_id: None,
                actor: None,
                payload: json!({}),
            })
            .collect())
    }
}

/// The numbers of the events one drain writes.
fn drained(log: &mut EventLog, store: &Flaky) -> Vec<u64> {
    let mut seen = Vec::new();
    log.drain_to(store, &mut |line| {
        seen.push(line["seq"].as_u64().unwrap());
        true
    });
    seen
}

/// A root whose last output stopped after `events` events.
fn stopped_after(events: u64) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    EventLog::open_on(&Flaky::new(events), root.path(), true);
    root
}

#[test]
fn a_read_that_fails_at_the_start_keeps_the_saved_position() {
    let root = stopped_after(2);
    let store = Flaky::new(4);
    store.fail_read(1);
    let mut log = EventLog::open_on(&store, root.path(), true);
    assert_eq!(drained(&mut log, &store), [3, 4]);
}

#[test]
fn a_read_that_fails_after_a_page_repeats_nothing() {
    let root = stopped_after(2);
    let store = Flaky::new(4);
    let mut log = EventLog::open_on(&store, root.path(), true);
    store.fail_read(2);
    assert_eq!(drained(&mut log, &store), [3, 4]);
    assert_eq!(drained(&mut log, &store), Vec::<u64>::new());
}

#[test]
fn a_cursor_that_cannot_be_read_for_a_while_is_no_first_start() {
    let root = stopped_after(2);
    let cursor = root.path().join(".factory/runs/log.cursor");
    let saved = std::fs::read(&cursor).unwrap();
    // a directory in its place: neither read nor opened, and not "not found"
    std::fs::remove_file(&cursor).unwrap();
    std::fs::create_dir(&cursor).unwrap();
    let store = Flaky::new(4);
    let mut log = EventLog::open_on(&store, root.path(), true);
    assert_eq!(drained(&mut log, &store), Vec::<u64>::new());

    std::fs::remove_dir(&cursor).unwrap();
    std::fs::write(&cursor, saved).unwrap();
    assert_eq!(drained(&mut log, &store), [3, 4]);

    // and the position is kept again
    let mut next = EventLog::open_on(&store, root.path(), true);
    assert_eq!(drained(&mut next, &store), Vec::<u64>::new());
}
