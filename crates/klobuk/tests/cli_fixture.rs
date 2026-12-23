//! The fixtures of `common` write a repository without starting `klobuk`. This compares what they
//! leave with what the program leaves, so that they cannot drift apart unnoticed.

mod common;

use std::collections::BTreeMap;
use std::path::Path;

use common::Repo;
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags};

/// Settings the fixture and the program both change; the last one keeps its value.
const SETTINGS: &[(&str, &str)] = &[
    ("scheduler.max_parallel", "4"),
    ("limits.after_reset", "wait"),
    ("scheduler.max_parallel", "4"),
];

/// Every flag of `issue create`, a non-ASCII title and a dependency.
const ISSUES: &[(&str, &[&str])] = &[
    (
        "zażółć gęślą jaźń",
        &[
            "--ready",
            "--scope",
            "src/**",
            "--scope",
            "docs/**",
            "--accept",
            "it works",
            "--accept",
            "it is tested",
            "--estimate",
            "S",
            "--label",
            "risky",
            "--label",
            "backend",
            "--priority",
            "1",
            "--source",
            "specs/001/tasks.md#T003",
            "--body",
            "first line\nsecond \"quoted\" line",
        ],
    ),
    ("the epic", &["--type", "epic"]),
    (
        "the child",
        &["--parent", "asf-2", "--dep", "asf-1", "--body-file", "body.md"],
    ),
];

#[test]
fn a_fixture_repository_is_the_one_the_program_makes() {
    let body = "\u{feff}from a file\r\nsecond line\r\n";

    let program = Repo::new();
    std::fs::write(program.path().join("body.md"), body).unwrap();
    program.ok(&["repo", "init", "--prefix", "asf"]);
    for (key, value) in SETTINGS {
        program.ok(&["config", "set", key, value]);
    }

    let fixture = Repo::initialised();
    std::fs::write(fixture.path().join("body.md"), body).unwrap();
    for (key, value) in SETTINGS {
        fixture.set_config(key, value);
    }

    // as `repo init` leaves it, before any issue writes the export
    assert_same(&program, &fixture);

    for (title, flags) in ISSUES {
        let by_program = program.create_issue_by_program(title, flags);
        assert_eq!(fixture.create_issue(title, flags), by_program);
    }
    for (id, status) in [("asf-1", "done"), ("asf-2", "cancelled")] {
        program.ok(&["issue", "status", id, status]);
        fixture.set_status(id, status);
    }
    assert_same(&program, &fixture);
}

#[track_caller]
fn assert_same(program: &Repo, fixture: &Repo) {
    let (made, written) = (files(program), files(fixture));
    assert_eq!(
        made.keys().collect::<Vec<_>>(),
        written.keys().collect::<Vec<_>>(),
        "not the same files"
    );
    for (name, content) in &made {
        assert_eq!(content, &written[name], "{name} differs");
    }
    let (made, written) = (database(program), database(fixture));
    assert_eq!(
        made.keys().collect::<Vec<_>>(),
        written.keys().collect::<Vec<_>>(),
        "not the same tables"
    );
    for (name, rows) in &made {
        assert_eq!(rows, &written[name], "{name} differs");
    }
}

/// Every file of the working tree and the exclude file, by relative name. The database is compared
/// by its content, so only its name is kept here.
fn files(repo: &Repo) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, repo: &Repo, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_string_lossy();
            let name = name.replace('\\', "/");
            if name == ".git" {
                continue;
            }
            if path.is_dir() {
                walk(root, &path, repo, out);
            } else if name.starts_with(".factory/factory.db") {
                out.insert(name, String::new());
            } else {
                let text = std::fs::read_to_string(&path).unwrap();
                out.insert(name, masked(&text, &root_of(repo)));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(repo.path(), repo.path(), repo, &mut out);
    let exclude = std::fs::read_to_string(repo.path().join(".git/info/exclude")).unwrap();
    out.insert(".git/info/exclude".into(), exclude);
    out
}

/// The schema, the journal mode and the rows of every table.
fn database(repo: &Repo) -> BTreeMap<String, Vec<String>> {
    let db = Connection::open_with_flags(
        repo.path().join(".factory/factory.db"),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .unwrap();
    let root = root_of(repo);
    let mut out = BTreeMap::new();
    let schema = rows(
        &db,
        "SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name",
        &root,
    );
    out.insert("(schema)".to_string(), schema);
    out.insert(
        "(journal mode)".to_string(),
        rows(&db, "PRAGMA journal_mode", &root),
    );
    let mut tables = db
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap();
    let names: Vec<String> = tables
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for name in names {
        let all = rows(&db, &format!("SELECT * FROM \"{name}\" ORDER BY rowid"), &root);
        out.insert(name, all);
    }
    out
}

fn rows(db: &Connection, sql: &str, root: &str) -> Vec<String> {
    let mut statement = db.prepare(sql).unwrap();
    let columns = statement.column_count();
    let mut found = statement.query([]).unwrap();
    let mut out = Vec::new();
    while let Some(row) = found.next().unwrap() {
        let values: Vec<String> = (0..columns)
            .map(|i| match row.get::<_, Value>(i).unwrap() {
                Value::Text(text) => masked(&text, root),
                other => format!("{other:?}"),
            })
            .collect();
        out.push(values.join(" | "));
    }
    out
}

/// The repository root as `repo init` stores it.
fn root_of(repo: &Repo) -> String {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--path-format=absolute", "--show-toplevel"])
        .current_dir(repo.path())
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// `text` without what two runs never share: the repository's own path, times and random ids. A time
/// or an id is masked only as a whole quoted or unquoted value.
fn masked(text: &str, root: &str) -> String {
    let time = |s: &str| {
        let b = s.as_bytes();
        b.len() >= 20 && b[4] == b'-' && b[10] == b'T' && b[b.len() - 1] == b'Z'
    };
    let ulid = |s: &str| s.len() == 26 && s.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase());
    text.replace(root, "<root>")
        .split('"')
        .map(|part| match part {
            p if time(p) => "<time>",
            p if ulid(p) => "<id>",
            p => p,
        })
        .collect::<Vec<_>>()
        .join("\"")
}
