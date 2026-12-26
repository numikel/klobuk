use std::sync::{Arc, Barrier};
use std::thread;

use klobuk_core::*;
use klobuk_store::SqliteStore;
use tempfile::TempDir;

fn open() -> (TempDir, SqliteStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("f.db")).unwrap();
    store.init_repo("D:/repo", "asf", "main").unwrap();
    (dir, store)
}

fn ready_issue(s: &SqliteStore, title: &str) -> Issue {
    s.create_issue(&NewIssue {
        title: title.into(),
        status: Status::Ready,
        ..NewIssue::default()
    })
    .unwrap()
}

fn claim_by(worker: &str) -> NewClaim {
    NewClaim {
        worker: worker.into(),
        ..NewClaim::default()
    }
}

#[test]
fn claim_sets_in_progress_and_records_fields() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    let c = s
        .claim(
            &a.id,
            &NewClaim {
                worker: "asf-1".into(),
                worktree: Some(".worktrees/asf-1".into()),
                branch: Some("feat/asf-1".into()),
                note: Some("first".into()),
                run_id: None,
            },
        )
        .unwrap();
    assert_eq!(c.issue_id, a.id);
    assert_eq!(c.worker, "asf-1");
    assert_eq!(c.branch.as_deref(), Some("feat/asf-1"));
    assert!(c.claimed_at.ends_with('Z'));
    assert_eq!(s.get_issue(&a.id).unwrap().unwrap().status, Status::InProgress);
    let active = s.active_claims().unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].worker, "asf-1");
}

#[test]
fn second_claim_is_already_claimed_with_worker_name() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    s.claim(&a.id, &claim_by("w1")).unwrap();
    let e = s.claim(&a.id, &claim_by("w2")).unwrap_err();
    assert_eq!(e, ClaimError::AlreadyClaimed { by: "w1".into() });
}

#[test]
fn claim_not_ready_for_backlog_or_blocked() {
    let (_d, s) = open();
    let b = s
        .create_issue(&NewIssue {
            title: "b".into(),
            ..NewIssue::default()
        })
        .unwrap();
    let e = s.claim(&b.id, &claim_by("w")).unwrap_err();
    assert_eq!(
        e,
        ClaimError::NotReady {
            status: Status::Backlog
        }
    );
    let e = s.claim(&"asf-9".parse().unwrap(), &claim_by("w")).unwrap_err();
    assert!(matches!(e, ClaimError::Store(StoreError::NotFound(_))));
}

#[test]
fn release_restores_ready_and_deletes_claim() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    s.claim(&a.id, &claim_by("w")).unwrap();
    s.release(&a.id).unwrap();
    assert!(s.active_claims().unwrap().is_empty());
    assert_eq!(s.get_issue(&a.id).unwrap().unwrap().status, Status::Ready);
    assert!(matches!(s.release(&a.id).unwrap_err(), StoreError::NotFound(_)));
    // re-claimable after release
    s.claim(&a.id, &claim_by("w2")).unwrap();
}

#[test]
fn a_release_records_the_change_of_status_it_makes() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    s.claim(&a.id, &claim_by("w")).unwrap();
    s.release(&a.id).unwrap();
    let last = s.events_since(0, 100).unwrap().pop().unwrap();
    assert_eq!(last.kind, "issue.status");
    assert_eq!(last.actor.as_deref(), Some("w"));
    assert_eq!(last.payload["from"], "in-progress");
    assert_eq!(last.payload["to"], "ready");

    // a status the release does not touch is not told again
    s.claim(&a.id, &claim_by("w")).unwrap();
    s.set_status(&a.id, Status::Blocked, "w").unwrap();
    let before = s.events_since(0, 100).unwrap().len();
    s.release(&a.id).unwrap();
    assert_eq!(s.events_since(0, 100).unwrap().len(), before + 1);
}

#[test]
fn an_update_that_widens_the_scope_records_the_added_files() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    let update = |p: IssuePatch| {
        s.update_issue(&a.id, &p).unwrap();
        s.events_since(0, 100).unwrap().pop().unwrap().payload
    };
    let scope = |globs: &[&str]| IssuePatch {
        file_scope: Some(globs.iter().map(ToString::to_string).collect()),
        ..IssuePatch::default()
    };
    assert_eq!(
        update(scope(&["src/**"]))["scope_added"],
        serde_json::json!(["src/**"])
    );
    assert_eq!(
        update(scope(&["src/**", "Cargo.toml"]))["scope_added"],
        serde_json::json!(["Cargo.toml"])
    );
    assert_eq!(update(scope(&["src/**"])), serde_json::json!({}));
    let title = IssuePatch {
        title: Some("b".into()),
        ..IssuePatch::default()
    };
    assert_eq!(update(title), serde_json::json!({}));
}

#[test]
fn release_keeps_non_in_progress_status() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    s.claim(&a.id, &claim_by("w")).unwrap();
    s.set_status(&a.id, Status::Blocked, "w").unwrap();
    s.release(&a.id).unwrap();
    assert_eq!(s.get_issue(&a.id).unwrap().unwrap().status, Status::Blocked);
}

#[test]
fn concurrent_claims_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.db");
    let s = SqliteStore::open(&path).unwrap();
    s.init_repo("D:/repo", "asf", "main").unwrap();
    let a = ready_issue(&s, "a");
    drop(s);

    let n = 8;
    let barrier = Arc::new(Barrier::new(n));
    let handles: Vec<_> = (0..n)
        .map(|i| {
            let path = path.clone();
            let id = a.id.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let store = SqliteStore::open(&path).unwrap();
                barrier.wait();
                store.claim(&id, &claim_by(&format!("w{i}")))
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let wins = results.iter().filter(|r| r.is_ok()).count();
    let losses = results
        .iter()
        .filter(|r| matches!(r, Err(ClaimError::AlreadyClaimed { .. })))
        .count();
    assert_eq!(wins, 1, "{results:?}");
    assert_eq!(losses, n - 1, "{results:?}");
}

#[test]
fn events_appended_for_mutations() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a"); // issue.created
    s.claim(&a.id, &claim_by("w")).unwrap(); // claim.taken
    s.add_comment(&NewComment {
        issue_id: a.id.clone(),
        author: "agent:w".into(),
        kind: CommentType::Status,
        to_lane: "all".into(),
        body: "started".into(),
        reply_to: None,
    })
    .unwrap(); // comment.added
    s.release(&a.id).unwrap(); // claim.released, issue.status
    let ev = s.events_since(0, 100).unwrap();
    let kinds: Vec<&str> = ev.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "issue.created",
            "claim.taken",
            "comment.added",
            "claim.released",
            "issue.status"
        ]
    );
    assert!(ev.iter().all(|e| e.issue_id.as_ref() == Some(&a.id)));
    assert_eq!(s.events_since(ev[1].seq, 100).unwrap().len(), 3);
    assert_eq!(s.events_since(0, 1).unwrap().len(), 1);
}

/// Two callers that read the same history: only one of them may write the next event of its kind.
#[test]
fn an_nth_event_is_appended_only_while_the_count_still_holds() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    let b = ready_issue(&s, "b");
    let event = |id: &IssueId| NewEvent {
        kind: "merge.extra_round".into(),
        issue_id: Some(id.clone()),
        run_id: None,
        actor: Some("human".into()),
        payload: serde_json::json!({ "round": 3 }),
    };
    assert!(s.append_nth_event(&event(&a.id), 0).unwrap());
    let before = s.events_since(0, 100).unwrap().len();
    assert!(!s.append_nth_event(&event(&a.id), 0).unwrap());
    assert_eq!(s.events_since(0, 100).unwrap().len(), before);
    // another issue has its own count, and the next one follows the first
    assert!(s.append_nth_event(&event(&b.id), 0).unwrap());
    assert!(s.append_nth_event(&event(&a.id), 1).unwrap());
}
