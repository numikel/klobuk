//! An approved merge item that waits because the main checkout has uncommitted changes, and an item
//! whose review rounds are used up.

use super::*;
use crate::commands::merge::{PARKED, PARKED_ERROR, UNPARKED};

fn event(seq: u64, kind: &str, payload: serde_json::Value) -> Event {
    Event {
        seq,
        ts: "2026-11-06T11:00:00Z".into(),
        kind: kind.into(),
        issue_id: Some(id("asf-2")),
        run_id: None,
        actor: None,
        payload,
    }
}

/// asf-2 was approved an hour ago and three files of main stop it.
fn parked() -> Snapshot {
    let mut s = desk(live(&["asf-2"]));
    s.review_required = true;
    let mut item = merge_item(
        1,
        "asf-2",
        MergeState::Reviewing,
        Some(&format!("{PARKED_ERROR}a.rs, b.rs, c.rs")),
        "2026-11-06T11:00:00Z",
    );
    item.run_id = Some("run-asf-2".into());
    s.queue.push(item);
    // newest first, as the loader keeps them
    s.events = vec![
        event(
            3,
            PARKED,
            serde_json::json!({ "merge_id": 1, "files": ["a.rs", "b.rs", "c.rs"] }),
        ),
        event(2, "merge.review_approved", serde_json::json!({})),
        event(1, "merge.review_started", serde_json::json!({ "round": 1 })),
    ];
    s.derive();
    s
}

fn shown(s: Snapshot, view: View) -> (App, String) {
    let mut a = App::new(s);
    a.view = view;
    let t = render_to_text(&a, 140, 50);
    (a, t)
}

const REASON: &str = "main has uncommitted changes: a.rs, b.rs (+1 more)";

#[test]
fn the_queue_shows_a_parked_item_as_approved_and_waiting() {
    let (mut a, t) = shown(parked(), View::Queue);
    assert!(t.contains("✓ approve"), "{t}");
    assert!(t.contains(&format!("approved, waiting: {REASON}")), "{t}");
    assert!(t.contains("you must act: commit or stash"), "{t}");
    assert!(!t.contains("⠋"), "nothing runs:\n{t}");

    a.handle_key(key('l'));
    let t = render_to_text(&a, 140, 50);
    let review = t
        .lines()
        .find(|l| l.contains("review · round 1"))
        .unwrap_or_else(|| panic!("{t}"));
    assert!(review.contains("[x]") && review.contains("approve"), "{review}");
}

#[test]
fn now_lists_a_parked_item_under_needs_you_with_what_to_do() {
    let (mut a, t) = shown(parked(), View::Now);
    assert!(t.contains("NEEDS YOU (1)"), "{t}");
    assert!(row_of(&t, "asf-2").contains(REASON), "{t}");
    assert!(t.contains("commit or stash"), "{t}");
    assert!(!t.contains("r retry"), "{t}");
    a.status = None;
    a.handle_key(key('r'));
    let said = a.status.clone().unwrap_or_default();
    assert!(said.contains("commit or stash"), "{said}");
}

#[test]
fn the_inbox_offers_no_merge_keys_for_a_parked_item() {
    let (_, t) = shown(parked(), View::Inbox);
    assert!(t.contains("commit or stash"), "{t}");
    assert!(t.contains("WAITING") && !t.contains("BLOCKER"), "{t}");
    assert!(!t.contains("verify again"), "{t}");
    assert!(!t.contains("reply to the worker"), "{t}");
}

#[test]
fn the_log_has_a_line_when_an_item_parks_and_one_when_it_moves_on() {
    let mut s = parked();
    s.events
        .insert(0, event(4, UNPARKED, serde_json::json!({ "merge_id": 1 })));
    let (_, t) = shown(s, View::Log);
    assert!(
        t.contains("approved, waiting: main has uncommitted changes"),
        "{t}"
    );
    assert!(t.contains("main is clean again, the merge goes on"), "{t}");
    assert!(
        !t.contains("merge.parked") && !t.contains("merge.unparked"),
        "{t}"
    );
}

/// asf-2 failed on a gate after its two `changes` rounds were used up.
#[test]
fn an_item_with_used_up_rounds_names_the_step_instead_of_a_retry() {
    let mut s = desk(live(&["asf-2"]));
    s.review_required = true;
    s.review_max_rounds = 2;
    s.changes_rounds.insert(id("asf-2"), 2);
    s.queue.push(merge_item(
        1,
        "asf-2",
        MergeState::Failed,
        Some("gate `test` failed (exit Some(101)) after rebase:\nboom"),
        "2026-11-06T11:00:00Z",
    ));
    s.derive();
    let step = "raise review.max_rounds (limit 2 reached)";

    let (_, queue) = shown(s.clone(), View::Queue);
    assert!(queue.contains(step), "{queue}");
    assert!(!queue.contains("r retry after a fix"), "{queue}");
    let (_, now) = shown(s, View::Now);
    assert!(now.contains(step), "{now}");
    assert!(!row_of(&now, "asf-2").contains("r retry"), "{now}");
}

/// A failed asf-2 with two `changes` verdicts at `max_rounds = 2`, and no review asked for yet.
fn spent_item() -> Snapshot {
    let mut s = desk(live(&["asf-2"]));
    s.review_max_rounds = 2;
    s.changes_rounds.insert(id("asf-2"), 2);
    s.queue.push(merge_item(
        1,
        "asf-2",
        MergeState::Failed,
        Some("review asks for changes on feat/asf-2:\n- x"),
        "2026-11-06T11:00:00Z",
    ));
    // the round events are still in the log after the review was turned off
    s.events = vec![event(
        1,
        "merge.review_started",
        serde_json::json!({ "round": 2 }),
    )];
    s
}

/// What `r` on the item does in `view`.
fn press_r(mut s: Snapshot, view: View) -> (Action, String) {
    s.derive();
    let mut a = App::new(s);
    a.view = view;
    a.status = None;
    let action = a.handle_key(key('r'));
    (action, a.status.clone().unwrap_or_default())
}

#[test]
fn r_on_a_spent_item_names_the_step_only_when_a_review_is_wanted() {
    let mut required = spent_item();
    required.review_required = true;
    let mut labelled = spent_item();
    labelled.review_on_labels = vec!["risky".into()];
    labelled.issues[0].labels = vec!["risky".into()];
    let mut none_allowed = required.clone();
    none_allowed.review_max_rounds = 0;
    none_allowed.changes_rounds.clear();
    none_allowed.queue[0].last_error = Some("gate `test` failed (exit Some(101)):\nboom".into());
    for view in [View::Queue, View::Now] {
        for (s, limit) in [(&required, 2), (&labelled, 2), (&none_allowed, 0)] {
            let (action, said) = press_r(s.clone(), view);
            assert_eq!(action, Action::None, "{view:?}");
            assert!(
                said.contains(&format!("raise review.max_rounds (limit {limit} reached)")),
                "{view:?}: {said}"
            );
        }
        let (action, said) = press_r(spent_item(), view);
        assert_eq!(action, Action::Retry(id("asf-2")), "{view:?}: {said}");
    }
}
