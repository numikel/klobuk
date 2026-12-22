//! Permission requests of a run, their answers, and the migration of a store that has none.

use klobuk_core::*;
use klobuk_store::{SqliteStore, SCHEMA_VERSION};
use rusqlite::Connection;

/// The exact schema SQL shipped before the `permissions` table existed.
const SCHEMA_V3: &str = include_str!("fixtures/schema_v3.sql");

fn store_with_run() -> (SqliteStore, Run) {
    let s = SqliteStore::open_in_memory().unwrap();
    s.init_repo("D:/invented/orchard", "kb", "main").unwrap();
    let issue = s
        .create_issue(&NewIssue {
            title: "prune".into(),
            ..NewIssue::default()
        })
        .unwrap();
    let run = new_run(&s, &issue.id);
    (s, run)
}

fn new_run(s: &SqliteStore, issue: &IssueId) -> Run {
    s.create_run(&NewRun {
        issue_id: issue.clone(),
        runtime: "fake".into(),
        worktree: ".worktrees/kb-1".into(),
        branch: "feat/kb-1".into(),
        base_sha: "abc".into(),
        budget_usd: None,
    })
    .unwrap()
}

const INPUT: &str = r#"{"command":"make orchard"}"#;

fn ask(s: &SqliteStore, run: &Run, tool: &str, input: &str) -> Permission {
    s.request_permission(&run.id, tool, input).unwrap()
}

#[test]
fn a_request_is_recorded_with_tool_input_and_time_and_waits() {
    let (s, run) = store_with_run();
    let p = ask(&s, &run, "Bash", INPUT);
    assert_eq!(p.state, PermissionState::Pending);
    assert_eq!((p.tool.as_str(), p.input.as_str()), ("Bash", INPUT));
    assert_eq!(p.run_id, run.id);
    assert_eq!(p.issue_id, run.issue_id);
    assert!(!p.asked_at.is_empty());
    assert_eq!(s.permission(p.id).unwrap().unwrap(), p);
    assert_eq!(s.pending_permissions().unwrap(), vec![p]);
}

#[test]
fn an_unknown_run_is_refused() {
    let (s, _) = store_with_run();
    assert!(matches!(
        s.request_permission("nope", "Bash", INPUT),
        Err(StoreError::NotFound(_))
    ));
}

#[test]
fn each_answer_settles_the_request_once() {
    let (s, run) = store_with_run();
    let once = ask(&s, &run, "Bash", INPUT);
    let done = s
        .answer_permission(once.id, &PermissionAnswer::Once, "human")
        .unwrap();
    assert_eq!(done.state, PermissionState::Allowed);
    assert!(matches!(
        s.answer_permission(once.id, &PermissionAnswer::Once, "human"),
        Err(StoreError::Conflict(_))
    ));

    let no = ask(&s, &run, "Bash", INPUT);
    assert_eq!(no.state, PermissionState::Pending, "once covers one call only");
    let done = s
        .answer_permission(no.id, &PermissionAnswer::Deny("use the script".into()), "human")
        .unwrap();
    assert_eq!(done.state, PermissionState::Denied);
    assert_eq!(done.reason.as_deref(), Some("use the script"));
    assert!(s.pending_permissions().unwrap().is_empty());
}

#[test]
fn a_denial_needs_a_reason() {
    let (s, run) = store_with_run();
    let p = ask(&s, &run, "Bash", INPUT);
    assert!(matches!(
        s.answer_permission(p.id, &PermissionAnswer::Deny("  \n".into()), "human"),
        Err(StoreError::Validation(_))
    ));
}

#[test]
fn a_grant_for_the_run_covers_exactly_that_tool_and_input_and_records_each_use() {
    let (s, run) = store_with_run();
    let first = ask(&s, &run, "Bash", INPUT);
    // a twin that waits at the same time is covered by the same answer
    let twin = ask(&s, &run, "Bash", INPUT);
    s.answer_permission(first.id, &PermissionAnswer::ForRun, "human")
        .unwrap();
    let twin = s.permission(twin.id).unwrap().unwrap();
    assert_eq!(
        (twin.state, twin.covered_by),
        (PermissionState::Allowed, Some(first.id))
    );

    let again = ask(&s, &run, "Bash", INPUT);
    assert_eq!(again.state, PermissionState::Allowed);
    assert_eq!(again.covered_by, Some(first.id));
    assert_ne!(again.id, first.id, "recorded each time");

    let reworded = r#"{"command":"make orchard","description":"other words"}"#;
    assert_eq!(ask(&s, &run, "Bash", reworded).covered_by, Some(first.id));

    for (tool, input) in [
        ("Write", INPUT),
        ("Bash", r#"{"command":"make orchard "}"#),
        ("Bash", r#"{"command":"make orchard","timeout":5}"#),
    ] {
        assert_eq!(
            ask(&s, &run, tool, input).state,
            PermissionState::Pending,
            "{tool} {input}"
        );
    }
}

#[test]
fn a_grant_and_its_pending_requests_end_with_the_run() {
    let (s, run) = store_with_run();
    let first = ask(&s, &run, "Bash", INPUT);
    s.answer_permission(first.id, &PermissionAnswer::ForRun, "human")
        .unwrap();
    let open = ask(&s, &run, "Write", INPUT);
    s.update_run(
        &run.id,
        &RunPatch {
            state: Some(RunState::Succeeded),
            ..RunPatch::default()
        },
    )
    .unwrap();
    assert!(s.pending_permissions().unwrap().is_empty());
    assert!(matches!(
        s.answer_permission(open.id, &PermissionAnswer::Once, "human"),
        Err(StoreError::Conflict(_))
    ));

    let next = new_run(&s, &run.issue_id);
    assert_eq!(ask(&s, &next, "Bash", INPUT).state, PermissionState::Pending);
}

#[test]
fn a_closed_or_silent_request_cannot_be_answered() {
    let (s, run) = store_with_run();
    let p = ask(&s, &run, "Bash", INPUT);
    s.close_permissions(&run.id, Some(("Bash", INPUT))).unwrap();
    assert_eq!(
        s.permission(p.id).unwrap().unwrap().state,
        PermissionState::Unanswered
    );
    assert!(matches!(
        s.answer_permission(p.id, &PermissionAnswer::Once, "human"),
        Err(StoreError::Conflict(_))
    ));
    let other = ask(&s, &run, "Write", INPUT);
    s.close_permissions(&run.id, Some(("Bash", INPUT))).unwrap();
    assert_eq!(s.pending_permissions().unwrap(), vec![other]);
    s.close_permissions(&run.id, None).unwrap();
    assert!(s.pending_permissions().unwrap().is_empty());
}

#[test]
fn a_request_whose_hook_stopped_looking_is_not_pending() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("factory.db");
    let s = SqliteStore::open(&db).unwrap();
    s.init_repo("D:/invented/orchard", "kb", "main").unwrap();
    let issue = s
        .create_issue(&NewIssue {
            title: "prune".into(),
            ..NewIssue::default()
        })
        .unwrap();
    let run = new_run(&s, &issue.id);
    let p = ask(&s, &run, "Bash", INPUT);
    let conn = Connection::open(&db).unwrap();
    conn.execute("UPDATE permissions SET seen_at = '2001-01-01T00:00:00Z'", [])
        .unwrap();
    assert!(s.pending_permissions().unwrap().is_empty());
    assert!(matches!(
        s.answer_permission(p.id, &PermissionAnswer::Once, "human"),
        Err(StoreError::Conflict(_))
    ));
    s.touch_permission(p.id).unwrap();
    assert_eq!(s.pending_permissions().unwrap().len(), 1);
}

#[test]
fn a_store_written_by_the_previous_schema_migrates_and_keeps_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("factory.db");
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(SCHEMA_V3).unwrap();
        conn.execute_batch(
            "INSERT INTO repos VALUES ('r1','D:/invented/orchard','kb',2,'main','2030-01-01T00:00:00Z');
             INSERT INTO issues (id,uid,title,type,status,created_at,updated_at)
               VALUES ('kb-1','u1','prune','task','in-progress','2030-01-01T00:00:00Z','2030-01-01T00:00:00Z');
             INSERT INTO runs (id,issue_id,runtime,worktree,branch,base_sha,state,started_at)
               VALUES ('r-1','kb-1','fake','.worktrees/kb-1','feat/kb-1','abc','working','2030-01-01T00:00:00Z');
             INSERT INTO validations (issue_id,kind,attempt,started_at,finished_at,ok)
               VALUES ('kb-1','verify',1,'2030-01-01T00:00:00Z','2030-01-01T00:01:00Z',1);",
        )
        .unwrap();
    }
    let s = SqliteStore::open(&db).unwrap();
    assert_eq!(SCHEMA_VERSION, 4);
    assert_eq!(s.schema_version().unwrap(), 4);
    let id: IssueId = "kb-1".parse().unwrap();
    assert_eq!(s.get_issue(&id).unwrap().unwrap().title, "prune");
    assert_eq!(s.runs(Some(&id), true).unwrap()[0].id, "r-1");
    assert_eq!(s.validations(Some(&id)).unwrap().len(), 1);
    assert_eq!(
        s.request_permission("r-1", "Bash", INPUT).unwrap().state,
        PermissionState::Pending
    );
}

/// A run that ended and was sent back (review changes, a failed gate, a conflict) keeps its id.
#[test]
fn an_ended_run_sent_back_starts_without_its_grants_and_requests() {
    for end in [RunState::Succeeded, RunState::Failed, RunState::Aborted] {
        let (s, run) = store_with_run();
        let granted = ask(&s, &run, "Bash", INPUT);
        s.answer_permission(granted.id, &PermissionAnswer::ForRun, "human")
            .unwrap();
        let open = ask(&s, &run, "Write", INPUT);
        for state in [end, RunState::Working] {
            let patch = RunPatch {
                state: Some(state),
                ..RunPatch::default()
            };
            s.update_run(&run.id, &patch).unwrap();
        }
        assert!(s.pending_permissions().unwrap().is_empty(), "{end}");
        assert_eq!(
            s.permission(open.id).unwrap().unwrap().state,
            PermissionState::Unanswered,
            "{end}"
        );
        let again = ask(&s, &run, "Bash", INPUT);
        assert_eq!(
            (again.state, again.covered_by),
            (PermissionState::Pending, None),
            "{end}"
        );
    }
}
