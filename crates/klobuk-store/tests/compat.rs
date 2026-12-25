//! A database file written by release 0.2.0 (rusqlite 0.41.1) opens and reads correctly.
//!
//! `fixtures/store_0_2_0.db` is binary on purpose: replaying SQL would only exercise the library under test.
//! It was written once through the `IssueStore` port with invented data. Do not regenerate it with a newer
//! library; add a second fixture when a later release needs the same guarantee.

use klobuk_core::*;
use klobuk_store::{SqliteStore, SCHEMA_VERSION};
use rusqlite::Connection;
use tempfile::TempDir;

const FIXTURE: &[u8] = include_bytes!("fixtures/store_0_2_0.db");

/// A private copy: opening a WAL database writes to it.
fn copy_of_fixture() -> (TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.db");
    std::fs::write(&path, FIXTURE).unwrap();
    (dir, path)
}

fn id(s: &str) -> IssueId {
    s.parse().unwrap()
}

#[track_caller]
fn assert_timestamp(s: &str) {
    assert!(s.len() == 20 && s.ends_with('Z'), "not a stored timestamp: {s}");
}

#[test]
fn a_store_written_by_0_2_0_reads_every_record() {
    // bytes 18 and 19 of the header are the read/write format version; 2 means WAL
    assert_eq!(&FIXTURE[18..20], &[2, 2], "the fixture must be a WAL database");
    let (_dir, path) = copy_of_fixture();
    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(s.journal_mode().unwrap(), "wal");

    let repo = s.repo().unwrap();
    assert_eq!(repo.root, "D:/invented/orchard");
    assert_eq!(repo.id_prefix, "kb");
    assert_eq!(repo.next_seq, 5);
    assert_eq!(repo.default_branch, "main");
    assert_timestamp(&repo.created_at);

    let issues = s.list_issues(&IssueFilter::default()).unwrap();
    let ids: Vec<&str> = issues.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["kb-1", "kb-2", "kb-3", "kb-4"]);
    let epic = &issues[0];
    assert_eq!(epic.kind, IssueType::Epic);
    assert_eq!(epic.title, "Zażółć gęślą jaźń: orchard epic");
    assert_eq!(epic.body, "first line\nsecond line with \"quotes\"");
    assert_eq!(epic.parent_id, None);
    assert_eq!(epic.closed_at, None);

    let task = &issues[1];
    assert_eq!(task.uid.len(), 26);
    assert_eq!(task.status, Status::InProgress);
    assert_eq!(task.priority, 1);
    assert_eq!(task.parent_id, Some(id("kb-1")));
    assert_eq!(task.file_scope, ["src/**", "README.md"]);
    assert_eq!(task.acceptance.len(), 2);
    assert_eq!(task.acceptance[0].verify.as_deref(), Some("cargo test"));
    assert_eq!(task.acceptance[1].verify, None);
    assert_eq!(task.estimate.as_deref(), Some("2h"));
    assert_eq!(task.labels, ["garden", "pilne"]);
    assert_eq!(task.source.as_deref(), Some("plan:orchard"));
    assert_timestamp(&task.created_at);
    assert_timestamp(&task.updated_at);
    assert_eq!(issues[3].status, Status::Cancelled);
    assert_timestamp(issues[3].closed_at.as_deref().unwrap());

    // the label filter runs `json_each` over the stored column
    let labelled = s
        .list_issues(&IssueFilter {
            label: Some("pilne".into()),
            ..IssueFilter::default()
        })
        .unwrap();
    assert_eq!(labelled.len(), 1);

    assert_eq!(
        s.deps().unwrap(),
        [Dep {
            issue_id: id("kb-3"),
            depends_on: id("kb-2")
        }]
    );

    let runs = s.runs(None, true).unwrap();
    assert_eq!(runs.len(), 1);
    let run = &runs[0];
    assert_eq!(run.issue_id, id("kb-2"));
    assert_eq!(run.attempt, 1);
    assert_eq!(run.runtime, "herdr");
    assert_eq!(run.agent_name.as_deref(), Some("kb-2"));
    assert_eq!(run.workspace_id.as_deref(), Some("w1"));
    assert_eq!(run.pane_id.as_deref(), Some("w1:p1"));
    assert_eq!(
        run.claude_session_id.as_deref(),
        Some("00000000-0000-4000-8000-000000000001")
    );
    assert_eq!(
        run.transcript_path.as_deref(),
        Some("D:/invented/transcripts/kb-2.jsonl")
    );
    assert_eq!(run.worktree, ".worktrees/kb-2");
    assert_eq!(run.branch, "feat/kb-2");
    assert_eq!(run.base_sha, "0123abc");
    assert_eq!(run.state, RunState::Working);
    assert_eq!(run.budget_usd, Some(7.5));
    assert_eq!(run.cost_usd, 1.234567);
    assert_eq!(run.input_tokens, 3_000_000_000);
    assert_eq!(run.output_tokens, 4321);
    assert_eq!(run.turns, 12);
    assert_eq!(run.tool_calls, 34);
    assert_eq!(run.exit_reason, None);
    assert_eq!(run.report_path, None);
    assert_timestamp(&run.started_at);
    assert_eq!(run.last_seen_at.as_deref(), Some("2026-01-02T03:04:05Z"));
    assert_eq!(run.finished_at, None);
    assert_eq!(run.herdr_revision, Some(7));

    let claims = s.active_claims().unwrap();
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].issue_id, id("kb-2"));
    assert_eq!(claims[0].worker, "kb-2");
    assert_eq!(claims[0].run_id.as_ref(), Some(&run.id));
    assert_eq!(claims[0].worktree.as_deref(), Some(".worktrees/kb-2"));
    assert_eq!(claims[0].branch.as_deref(), Some("feat/kb-2"));
    assert_eq!(claims[0].note.as_deref(), Some("first attempt"));
    assert_timestamp(&claims[0].claimed_at);

    let queue = s.merge_queue().unwrap();
    assert_eq!(queue.len(), 1);
    let m = &queue[0];
    assert_eq!(m.issue_id, id("kb-2"));
    assert_eq!(m.run_id.as_ref(), Some(&run.id));
    assert_eq!(m.branch, "feat/kb-2");
    assert_eq!(m.state, MergeState::Gating);
    assert_eq!(m.attempts, 1);
    assert_eq!(m.head_sha.as_deref(), Some("4567def"));
    assert_eq!(m.rebased_onto.as_deref(), Some("89ab012"));
    assert_eq!(m.pr_url.as_deref(), Some("https://example.com/orchard/pull/1"));
    assert_eq!(
        m.gate_results,
        [GateResult {
            name: "test".into(),
            ok: false,
            exit_code: Some(101),
            duration_ms: 1500,
            tail: "1 test failed\nzażółć".into(),
            attempts: 2,
            skipped: None,
        }]
    );
    assert_eq!(m.last_error.as_deref(), Some("gate test failed"));
    assert_timestamp(&m.enqueued_at);
    assert_timestamp(&m.updated_at);

    let comments = s.comments(&id("kb-2")).unwrap();
    let kinds: Vec<CommentType> = comments.iter().map(|c| c.kind).collect();
    assert_eq!(
        kinds,
        [CommentType::Question, CommentType::Answer, CommentType::Fyi]
    );
    assert_eq!(comments[0].author, "agent:kb-2");
    assert_eq!(comments[0].to_lane, "human");
    assert_eq!(comments[0].body, "which trees first?");
    assert_timestamp(comments[0].resolved_at.as_deref().unwrap());
    assert_eq!(comments[1].reply_to, Some(comments[0].id));
    // the stored cursor still hides the ANSWER the lane had read
    let unread = s.inbox("kb-2", true, false).unwrap();
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0].body, "rain expected");

    let events = s.events_since(0, 1000).unwrap();
    assert_eq!(events.first().unwrap().seq, 1);
    let note = events.iter().find(|e| e.kind == "orchard.note").unwrap();
    assert_eq!(note.issue_id, Some(id("kb-2")));
    assert_eq!(note.run_id.as_ref(), Some(&run.id));
    assert_eq!(note.actor.as_deref(), Some("human"));
    assert_eq!(
        note.payload,
        serde_json::json!({ "rows": [1, 2, 3], "note": "jabłka", "ratio": 0.5 })
    );
}

#[test]
fn a_store_written_by_0_2_0_takes_new_writes_and_stays_sound() {
    let (_dir, path) = copy_of_fixture();
    let s = SqliteStore::open(&path).unwrap();
    let added = s
        .create_issue(&NewIssue {
            title: "press the cider".into(),
            status: Status::Ready,
            ..NewIssue::default()
        })
        .unwrap();
    assert_eq!(added.id, id("kb-5"), "the stored sequence goes on");
    s.claim(
        &added.id,
        &NewClaim {
            worker: "kb-5".into(),
            ..NewClaim::default()
        },
    )
    .unwrap();
    drop(s);

    let s = SqliteStore::open(&path).unwrap();
    assert_eq!(s.active_claims().unwrap().len(), 2);
    drop(s);

    let conn = Connection::open(&path).unwrap();
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let dangling: i64 = conn
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(dangling, 0);
}
