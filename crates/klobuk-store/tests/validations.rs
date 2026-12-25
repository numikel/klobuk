//! The durable record of validation runs, and the migration of a store that has none.

use klobuk_core::*;
use klobuk_store::{SqliteStore, SCHEMA_VERSION};
use rusqlite::Connection;

/// The exact schema SQL shipped before the `validations` table existed.
const SCHEMA_V2: &str = include_str!("fixtures/schema_v2.sql");

fn store_with_task() -> (SqliteStore, IssueId) {
    let s = SqliteStore::open_in_memory().unwrap();
    s.init_repo("D:/invented/orchard", "kb", "main").unwrap();
    let issue = s
        .create_issue(&NewIssue {
            title: "prune".into(),
            ..NewIssue::default()
        })
        .unwrap();
    (s, issue.id)
}

fn gate(name: &str, ok: bool, tail: &str) -> GateResult {
    GateResult {
        name: name.into(),
        ok,
        exit_code: Some(if ok { 0 } else { 101 }),
        duration_ms: 1500,
        tail: tail.into(),
        attempts: 3,
        skipped: None,
    }
}

fn new(issue: &IssueId, kind: ValidationKind, ok: bool) -> NewValidation {
    NewValidation {
        issue_id: issue.clone(),
        run_id: Some("run-1".into()),
        kind,
        attempt: None,
        head: Some("abc1234".into()),
        started_at: "2030-01-01T10:00:00Z".into(),
        ok,
        note: (!ok).then(|| "gate `test` failed".into()),
        gates: vec![gate("fmt", true, ""), gate("test", ok, "zażółć\ntail")],
    }
}

#[test]
fn a_recorded_validation_reads_back_with_every_gate_newest_first() {
    let (s, id) = store_with_task();
    s.record_validation(&new(&id, ValidationKind::Verify, false))
        .unwrap();
    s.record_validation(&new(&id, ValidationKind::Merge, true))
        .unwrap();

    let all = s.validations(Some(&id)).unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].kind, ValidationKind::Merge);
    let v = &all[1];
    assert_eq!(v.kind, ValidationKind::Verify);
    assert_eq!(v.issue_id, id);
    assert_eq!(v.run_id.as_deref(), Some("run-1"));
    assert_eq!(v.head.as_deref(), Some("abc1234"));
    assert_eq!(v.started_at, "2030-01-01T10:00:00Z");
    assert_eq!(v.finished_at.len(), 20, "{}", v.finished_at);
    assert!(!v.ok);
    assert_eq!(v.note.as_deref(), Some("gate `test` failed"));
    assert_eq!(v.gates, new(&id, ValidationKind::Verify, false).gates);
}

#[test]
fn attempts_count_per_issue_and_kind_unless_the_caller_names_one() {
    let (s, id) = store_with_task();
    let first = s
        .record_validation(&new(&id, ValidationKind::Verify, false))
        .unwrap();
    let other = s
        .record_validation(&new(&id, ValidationKind::Merge, true))
        .unwrap();
    let second = s
        .record_validation(&new(&id, ValidationKind::Verify, true))
        .unwrap();
    assert_eq!((first.attempt, other.attempt, second.attempt), (1, 1, 2));
    let named = s
        .record_validation(&NewValidation {
            attempt: Some(7),
            ..new(&id, ValidationKind::Main, true)
        })
        .unwrap();
    assert_eq!(named.attempt, 7);
}

#[test]
fn an_unknown_issue_is_refused() {
    let (s, _) = store_with_task();
    let ghost: IssueId = "kb-99".parse().unwrap();
    let err = s
        .record_validation(&new(&ghost, ValidationKind::Verify, true))
        .unwrap_err();
    assert!(matches!(err, StoreError::NotFound(_)), "{err}");
    assert!(s.validations(None).unwrap().is_empty());
}

#[test]
fn a_store_written_by_the_previous_schema_migrates_and_keeps_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(SCHEMA_V2).unwrap();
        conn.execute_batch(
            "INSERT INTO repos (id, root, id_prefix, next_seq, default_branch, created_at)
               VALUES ('R1', 'D:/invented/orchard', 'kb', 2, 'main', '2026-11-01T10:00:00Z');
             INSERT INTO issues (id, uid, title, type, status, created_at, updated_at)
               VALUES ('kb-1', 'U1', 'old', 'task', 'in-review', '2026-11-01T10:00:00Z', '2026-11-01T10:00:00Z');
             INSERT INTO merge_queue (issue_id, branch, state, gate_results, enqueued_at, updated_at)
               VALUES ('kb-1', 'feat/kb-1', 'queued', '[]', '2026-11-01T10:10:00Z', '2026-11-01T10:10:00Z');",
        )
        .unwrap();
    }

    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(SCHEMA_VERSION, 4);
    assert_eq!(s.schema_version().unwrap(), 4);
    let id: IssueId = "kb-1".parse().unwrap();
    assert_eq!(s.get_issue(&id).unwrap().unwrap().title, "old");
    assert_eq!(s.merge_queue().unwrap().len(), 1);
    // what happened before the migration is simply absent
    assert!(s.validations(Some(&id)).unwrap().is_empty());
    s.record_validation(&new(&id, ValidationKind::Main, true))
        .unwrap();
    drop(s);

    let again = SqliteStore::open(&path).unwrap();
    assert_eq!(
        again.validations(None).unwrap().len(),
        1,
        "a second open keeps them"
    );
}
