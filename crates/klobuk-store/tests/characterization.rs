//! What klobuk's store does on its storage and JSON libraries, pinned so that updating them cannot
//! change it unnoticed. Raw `rusqlite` connections stand for the other processes and look at the file.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use klobuk_core::*;
use klobuk_store::SqliteStore;
use rusqlite::Connection;
use tempfile::TempDir;

/// An initialised store and the path of its database file.
fn open() -> (TempDir, PathBuf, SqliteStore) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("factory.db");
    let store = SqliteStore::open(&path).unwrap();
    store.init_repo("D:/repo", "asf", "main").unwrap();
    (dir, path, store)
}

fn new_issue(title: &str) -> NewIssue {
    NewIssue {
        title: title.into(),
        ..NewIssue::default()
    }
}

fn count_issues(c: &Connection) -> i64 {
    c.query_row("SELECT count(*) FROM issues", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn a_writer_waits_for_a_lock_held_by_another_connection() {
    const HELD: Duration = Duration::from_millis(300);
    let (_dir, path, store) = open();
    let releasing = AtomicBool::new(false);
    let (locked, is_locked) = mpsc::channel();

    std::thread::scope(|s| {
        s.spawn(|| {
            let other = Connection::open(&path).unwrap();
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            locked.send(Instant::now()).unwrap();
            std::thread::sleep(HELD);
            releasing.store(true, Ordering::SeqCst);
            other.execute_batch("COMMIT").unwrap();
        });
        let since = is_locked.recv().unwrap();
        store.create_issue(&new_issue("waited")).unwrap();
        assert!(
            releasing.load(Ordering::SeqCst),
            "written while the other connection held the lock"
        );
        assert!(since.elapsed() >= HELD, "{:?}", since.elapsed());
    });
}

#[test]
fn a_reader_keeps_its_view_while_a_writer_commits() {
    let (_dir, path, store) = open();
    store.create_issue(&new_issue("before")).unwrap();
    let reader = Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    assert_eq!(count_issues(&reader), 1); // the read transaction starts with this read

    store.create_issue(&new_issue("during")).unwrap();

    assert_eq!(
        count_issues(&reader),
        1,
        "the open transaction sees the old state"
    );
    assert_eq!(store.list_issues(&IssueFilter::default()).unwrap().len(), 2);
    reader.execute_batch("COMMIT").unwrap();
    assert_eq!(count_issues(&reader), 2, "a new read sees the write");
}

#[test]
fn all_issue_filters_combine() {
    let (_dir, _path, store) = open();
    let epic = || {
        let mut n = new_issue("epic");
        n.kind = IssueType::Epic;
        store.create_issue(&n).unwrap().id
    };
    let (parent, other_parent) = (epic(), epic());
    let wanted = NewIssue {
        status: Status::Ready,
        kind: IssueType::Review,
        labels: vec!["first".into(), "risky".into()],
        parent_id: Some(parent.clone()),
        ..new_issue("wanted")
    };
    // each of the others differs from the wanted one in exactly one filtered field
    let others = [
        NewIssue {
            status: Status::Backlog,
            ..wanted.clone()
        },
        NewIssue {
            kind: IssueType::Task,
            ..wanted.clone()
        },
        NewIssue {
            labels: vec!["first".into()],
            ..wanted.clone()
        },
        NewIssue {
            parent_id: Some(other_parent),
            ..wanted.clone()
        },
    ];
    for n in &others {
        store.create_issue(n).unwrap();
    }
    let wanted = store.create_issue(&wanted).unwrap();

    let found = store
        .list_issues(&IssueFilter {
            status: Some(Status::Ready),
            kind: Some(IssueType::Review),
            label: Some("risky".into()),
            parent: Some(parent),
        })
        .unwrap();
    assert_eq!(found, vec![wanted]);
}

#[test]
fn text_survives_a_reopen_unchanged() {
    let title = "Zażółć gęślą jaźń 🦀 \"double\" 'single' `back` \\ nul:\0:end";
    let line = "Pchnąć w tę łódź jeża 👩‍💻 \"'\\ \0\r\n\t%_;--\n";
    let body = line.repeat((1 << 20) / line.len() + 1);
    assert!(body.len() > 1 << 20);
    let (_dir, path, store) = open();
    let id = store
        .create_issue(&NewIssue {
            body: body.clone(),
            ..new_issue(title)
        })
        .unwrap()
        .id;
    drop(store);

    let store = SqliteStore::open(&path).unwrap();
    let read = store.get_issue(&id).unwrap().unwrap();
    assert_eq!(read.title, title);
    // not assert_eq!: a failure would print both megabytes
    assert!(
        read.body == body,
        "the body changed: {} bytes written, {} read",
        body.len(),
        read.body.len()
    );
}

#[test]
fn an_event_payload_is_stored_as_the_same_text() {
    let (_dir, path, store) = open();
    let seq = store
        .append_event(&NewEvent {
            kind: "test.payload".into(),
            issue_id: None,
            run_id: None,
            actor: None,
            payload: serde_json::json!({
                "big": u64::MAX,
                "tenth": 0.1,
                "huge": 1e21,
                "separator": "a\u{2028}b",
                "nested": { "list": [1, { "deep": null }], "yes": true },
            }),
        })
        .unwrap();

    let stored: String = Connection::open(&path)
        .unwrap()
        .query_row("SELECT payload FROM events WHERE seq = ?1", [seq as i64], |r| {
            r.get(0)
        })
        .unwrap();
    // keys in alphabetical order, no spaces, U+2028 as the character itself
    let expected = concat!(
        r#"{"big":18446744073709551615,"huge":1e+21,"nested":{"list":[1,{"deep":null}],"yes":true},"#,
        "\"separator\":\"a\u{2028}b\",",
        r#""tenth":0.1}"#,
    );
    assert_eq!(stored, expected);
}

#[test]
fn a_damaged_row_is_an_error_not_a_panic() {
    let (_dir, path, store) = open();
    let id = store
        .create_issue(&NewIssue {
            labels: vec!["risky".into()],
            ..new_issue("a")
        })
        .unwrap()
        .id;
    let raw = Connection::open(&path).unwrap();
    let set_labels = |text: &str| {
        let changed = raw
            .execute("UPDATE issues SET labels = ?1 WHERE id = ?2", [text, id.as_str()])
            .unwrap();
        assert_eq!(changed, 1);
    };

    set_labels(r#"["risky""#);
    let one = store.get_issue(&id);
    assert!(matches!(one, Err(StoreError::Backend(_))), "{one:?}");
    let all = store.list_issues(&IssueFilter::default());
    assert!(matches!(all, Err(StoreError::Backend(_))), "{all:?}");

    set_labels(r#"["repaired"]"#);
    assert_eq!(store.get_issue(&id).unwrap().unwrap().labels, ["repaired"]);
    assert_eq!(store.list_issues(&IssueFilter::default()).unwrap().len(), 1);
}
