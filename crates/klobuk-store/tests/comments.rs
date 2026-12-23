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

fn comment(
    s: &SqliteStore,
    issue: &IssueId,
    author: &str,
    kind: CommentType,
    to: &str,
    body: &str,
) -> Comment {
    s.add_comment(&NewComment {
        issue_id: issue.clone(),
        author: author.into(),
        kind,
        to_lane: to.into(),
        body: body.into(),
        reply_to: None,
    })
    .unwrap()
}

fn ids(v: &[Comment]) -> Vec<i64> {
    v.iter().map(|c| c.id).collect()
}

#[test]
fn comment_roundtrip_and_order() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    let c1 = comment(&s, &a.id, "human", CommentType::Decision, "all", "use sqlite");
    let c2 = s
        .add_comment(&NewComment {
            issue_id: a.id.clone(),
            author: "agent:asf-1".into(),
            kind: CommentType::Answer,
            to_lane: "human".into(),
            body: "ack".into(),
            reply_to: Some(c1.id),
        })
        .unwrap();
    assert!(c2.id > c1.id);
    assert_eq!(c2.reply_to, Some(c1.id));
    let all = s.comments(&a.id).unwrap();
    assert_eq!(ids(&all), vec![c1.id, c2.id]);
    assert_eq!(all[0].kind, CommentType::Decision);
    assert!(all[0].created_at.ends_with('Z'));
}

#[test]
fn comment_validation() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    let e = s
        .add_comment(&NewComment {
            issue_id: "asf-9".parse().unwrap(),
            author: "human".into(),
            kind: CommentType::Fyi,
            to_lane: "all".into(),
            body: "x".into(),
            reply_to: None,
        })
        .unwrap_err();
    assert!(matches!(e, StoreError::NotFound(_)));
    let e = s
        .add_comment(&NewComment {
            issue_id: a.id.clone(),
            author: "human".into(),
            kind: CommentType::Fyi,
            to_lane: "all".into(),
            body: "   ".into(),
            reply_to: None,
        })
        .unwrap_err();
    assert!(matches!(e, StoreError::Validation(_)));
    let e = s
        .add_comment(&NewComment {
            issue_id: a.id.clone(),
            author: "human".into(),
            kind: CommentType::Fyi,
            to_lane: "all".into(),
            body: "x".into(),
            reply_to: Some(999),
        })
        .unwrap_err();
    assert!(matches!(e, StoreError::NotFound(_)));
}

#[test]
fn inbox_filters_by_relevance() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a"); // claimed by lane asf-1
    let b = ready_issue(&s, "b"); // claimed by lane asf-2
    let c = ready_issue(&s, "c"); // unclaimed
    s.claim(
        &a.id,
        &NewClaim {
            worker: a.id.to_string(),
            ..NewClaim::default()
        },
    )
    .unwrap();
    s.claim(
        &b.id,
        &NewClaim {
            worker: b.id.to_string(),
            ..NewClaim::default()
        },
    )
    .unwrap();

    let own = comment(
        &s,
        &a.id,
        "agent:asf-2",
        CommentType::Question,
        "asf-1",
        "on my issue, addressed to me",
    );
    let addressed = comment(
        &s,
        &c.id,
        "agent:asf-2",
        CommentType::Fyi,
        "asf-1",
        "on other issue, to me",
    );
    let broadcast = comment(&s, &c.id, "agent:asf-2", CommentType::Decision, "all", "to all");
    let human = comment(&s, &c.id, "human", CommentType::Status, "asf-2", "human to asf-2");
    let _peer = comment(
        &s,
        &b.id,
        "agent:asf-2",
        CommentType::Status,
        "asf-2",
        "peer note, not for asf-1",
    );

    let inbox = s.inbox("asf-1", true, false).unwrap();
    assert_eq!(ids(&inbox), vec![own.id, addressed.id, broadcast.id, human.id]);

    let everything = s.inbox("asf-1", true, true).unwrap();
    assert_eq!(everything.len(), 5);
}

#[test]
fn inbox_cursor_advances_unless_peek() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    s.claim(
        &a.id,
        &NewClaim {
            worker: "asf-1".into(),
            ..NewClaim::default()
        },
    )
    .unwrap();
    comment(&s, &a.id, "human", CommentType::Question, "asf-1", "q1");
    assert_eq!(s.inbox("asf-1", true, false).unwrap().len(), 1, "peek");
    assert_eq!(s.inbox("asf-1", true, false).unwrap().len(), 1, "peek again");
    assert_eq!(s.inbox("asf-1", false, false).unwrap().len(), 1, "read");
    assert_eq!(s.inbox("asf-1", false, false).unwrap().len(), 0, "nothing new");
    comment(&s, &a.id, "human", CommentType::Question, "asf-1", "q2");
    let newer = s.inbox("asf-1", false, false).unwrap();
    assert_eq!(newer.len(), 1);
    assert_eq!(newer[0].body, "q2");
    // cursors are per lane: another lane still sees both
    assert_eq!(s.inbox("asf-7", true, true).unwrap().len(), 2);
}

#[test]
fn orchestrator_sees_all_and_own_comments_are_excluded() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    let b = ready_issue(&s, "b");
    comment(&s, &a.id, "agent:asf-1", CommentType::Status, "asf-2", "a to 2");
    comment(&s, &b.id, "agent:asf-2", CommentType::Status, "asf-1", "b to 1");
    comment(
        &s,
        &b.id,
        "orchestrator",
        CommentType::Fyi,
        "all",
        "from orchestrator",
    );
    let inbox = s.inbox(LANE_ORCHESTRATOR, true, false).unwrap();
    assert_eq!(inbox.len(), 2, "orchestrator does not see its own comments");
    assert!(inbox.iter().all(|c| c.author != "orchestrator"));
    // a lane never sees its own comments either
    let mine = s.inbox("asf-1", true, false).unwrap();
    let bodies: Vec<&str> = mine.iter().map(|c| c.body.as_str()).collect();
    assert_eq!(
        bodies,
        ["b to 1", "from orchestrator"],
        "own comment excluded, `to: all` included"
    );
}

#[test]
fn mark_read_advances_only_the_cursor_of_that_issue_and_lane() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    let b = ready_issue(&s, "b");
    comment(&s, &a.id, "agent:asf-1", CommentType::Question, "human", "a1");
    comment(&s, &a.id, "agent:asf-1", CommentType::Status, "human", "a2");
    comment(&s, &b.id, "agent:asf-2", CommentType::Question, "human", "b1");
    assert_eq!(s.inbox("human", true, false).unwrap().len(), 3);

    assert_eq!(
        s.mark_read("human", &a.id).unwrap(),
        2,
        "both unread comments of a"
    );
    let left = s.inbox("human", true, false).unwrap();
    assert_eq!(left.len(), 1, "b stays unread");
    assert_eq!(left[0].body, "b1");
    assert_eq!(s.mark_read("human", &a.id).unwrap(), 0, "nothing left on a");

    // a later comment on the same issue is unread again; other lanes are untouched
    comment(&s, &a.id, "agent:asf-1", CommentType::Status, "human", "a3");
    assert_eq!(s.inbox("human", true, false).unwrap().len(), 2);
    assert_eq!(s.inbox(LANE_ORCHESTRATOR, true, false).unwrap().len(), 4);
    assert!(s.mark_read("  ", &a.id).is_err(), "empty lane is refused");
}

fn blocker(s: &SqliteStore, issue: &IssueId, author: &str) -> i64 {
    comment(s, issue, author, CommentType::Blocker, "human", "stuck").id
}

fn resolved(s: &SqliteStore, issue: &IssueId, id: i64) -> bool {
    let all = s.comments(issue).unwrap();
    all.iter().find(|c| c.id == id).unwrap().resolved_at.is_some()
}

fn run_of(s: &SqliteStore, issue: &IssueId) -> Run {
    s.create_run(&NewRun {
        issue_id: issue.clone(),
        runtime: "fake".into(),
        worktree: ".worktrees/a".into(),
        branch: "feat/a".into(),
        base_sha: "base".into(),
        budget_usd: None,
    })
    .unwrap()
}

fn to(s: &SqliteStore, run: &Run, state: RunState) {
    let patch = RunPatch {
        state: Some(state),
        ..RunPatch::default()
    };
    s.update_run(&run.id, &patch).unwrap();
}

/// A worker's own BLOCKER and one of the orchestrator on a fresh issue with a run.
fn blocked_pair(s: &SqliteStore) -> (IssueId, Run, i64, i64) {
    let a = ready_issue(s, "a");
    let run = run_of(s, &a.id);
    let own = blocker(s, &a.id, &format!("agent:{}", a.id));
    let theirs = blocker(s, &a.id, "orchestrator");
    (a.id, run, own, theirs)
}

#[test]
fn a_session_that_goes_on_by_itself_leaves_its_own_blocker_open() {
    for stopped in [RunState::Blocked, RunState::Stalled] {
        let (_d, s) = open();
        let (a, run, own, theirs) = blocked_pair(&s);
        to(&s, &run, stopped);
        assert!(!resolved(&s, &a, theirs), "{stopped}: nothing went on yet");
        to(&s, &run, RunState::Working);
        assert!(resolved(&s, &a, theirs), "{stopped}: the run goes on");
        assert!(!resolved(&s, &a, own), "{stopped}: nobody answered the worker");
    }
}

#[test]
fn a_session_that_goes_on_by_itself_leaves_what_nobody_answered_open() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    let run = run_of(&s, &a.id);
    let waited = blocker(&s, &a.id, "orchestrator");
    let unsent = blocker(&s, &a.id, "orchestrator");
    let other_agent = blocker(&s, &a.id, "agent:asf-9");
    let prompt = blocker(&s, &a.id, "orchestrator");
    to(&s, &run, RunState::Blocked);
    for (kind, payload) in [
        ("run.owner_wait", serde_json::json!({ "comment_id": waited })),
        (
            "run.answer_unsent",
            serde_json::json!({ "comment_id": 99, "blocker": unsent }),
        ),
    ] {
        s.append_event(&NewEvent {
            kind: kind.into(),
            issue_id: Some(a.id.clone()),
            run_id: Some(run.id.clone()),
            actor: None,
            payload,
        })
        .unwrap();
    }
    to(&s, &run, RunState::Working);
    assert!(resolved(&s, &a.id, prompt), "the prompt is left");
    assert!(
        !resolved(&s, &a.id, waited),
        "the run waited on it and nobody answered"
    );
    assert!(!resolved(&s, &a.id, unsent), "the answer never arrived");
    assert!(!resolved(&s, &a.id, other_agent), "it is not about this session");
}

#[test]
fn a_run_that_goes_on_past_the_worker_resolves_every_blocker() {
    for (from, on) in [
        (RunState::Starting, RunState::Working),
        (RunState::Failed, RunState::Working),
        (RunState::Working, RunState::Finishing),
        (RunState::Finishing, RunState::Verifying),
        (RunState::Verifying, RunState::Succeeded),
    ] {
        let (_d, s) = open();
        let a = ready_issue(&s, "a");
        let run = run_of(&s, &a.id);
        to(&s, &run, from);
        let id = blocker(&s, &a.id, &format!("agent:{}", a.id));
        to(&s, &run, on);
        assert!(resolved(&s, &a.id, id), "{from} -> {on}");
    }
}

#[test]
fn a_queued_or_merged_item_resolves_the_blockers_of_its_issue() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    let first = blocker(&s, &a.id, "orchestrator");
    let item = s.enqueue_merge(&a.id, None, "feat/a").unwrap();
    assert!(resolved(&s, &a.id, first), "enqueued");
    for state in [MergeState::Queued, MergeState::Merged] {
        let patch = |state| MergePatch {
            state: Some(state),
            ..MergePatch::default()
        };
        s.update_merge(item.id, &patch(MergeState::Failed)).unwrap();
        let id = blocker(&s, &a.id, "orchestrator");
        assert!(!resolved(&s, &a.id, id), "failed");
        s.update_merge(item.id, &patch(state)).unwrap();
        assert!(resolved(&s, &a.id, id), "{state}");
    }
}

#[test]
fn a_finished_issue_resolves_its_blockers_old_ones_too() {
    for end in [Status::Done, Status::Cancelled] {
        let (dir, s) = open();
        let a = ready_issue(&s, "a");
        let id = blocker(&s, &a.id, "orchestrator");
        s.set_status(&a.id, end, "human").unwrap();
        assert!(resolved(&s, &a.id, id), "{end}");
        // as a repository from before this rule has it: no time on the comment
        rusqlite::Connection::open(dir.path().join("f.db"))
            .unwrap()
            .execute(
                "UPDATE comments SET resolved_at = NULL, created_at = '2026-01-02T03:04:05Z'",
                [],
            )
            .unwrap();
        assert!(resolved(&s, &a.id, id), "{end}: counted without a manual step");
        let inbox = s.inbox("human", true, false).unwrap();
        assert!(inbox[0].resolved_at.is_some(), "{end}: the inbox says so too");
    }
}

#[test]
fn an_answer_resolves_the_blocker_it_replies_to() {
    let (_d, s) = open();
    let a = ready_issue(&s, "a");
    let id = blocker(&s, &a.id, "orchestrator");
    s.add_comment(&NewComment {
        issue_id: a.id.clone(),
        author: "human".into(),
        kind: CommentType::Answer,
        to_lane: a.id.to_string(),
        body: "go".into(),
        reply_to: Some(id),
    })
    .unwrap();
    assert!(resolved(&s, &a.id, id));
}

#[test]
fn a_blocker_posted_after_its_issue_closed_stays_open() {
    let store = SqliteStore::open_in_memory().unwrap();
    store.init_repo("D:/repo", "asf", "main").unwrap();
    let issue = store
        .create_issue(&NewIssue {
            title: "add greeting".into(),
            ..NewIssue::default()
        })
        .unwrap();
    store.set_status(&issue.id, Status::Done, "orchestrator").unwrap();
    // what the merge queue writes when the default branch is red after the merge, in the same second
    let red = store
        .add_comment(&NewComment {
            issue_id: issue.id.clone(),
            author: "orchestrator".into(),
            kind: CommentType::Blocker,
            to_lane: "human".into(),
            body: "main red after merge: gate `test` failed".into(),
            reply_to: None,
        })
        .unwrap();
    assert_eq!(red.resolved_at, None);
    assert_eq!(store.comments(&issue.id).unwrap()[0].resolved_at, None);
}
