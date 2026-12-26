//! The verification stage of the Queue view, the history of a task's validations and the keys of both.

use super::*;
use crate::tui::snapshot::LoopInfo;
use crate::worker::GateLive;
use klobuk_core::{Validation, ValidationKind};
use klobuk_store::serve_pulse::{LoopState, ServeMode};

fn gate(name: &str, ok: bool, tail: &str) -> GateResult {
    GateResult {
        name: name.into(),
        ok,
        exit_code: Some(if ok { 0 } else { 101 }),
        duration_ms: 41_000,
        tail: tail.into(),
        attempts: 2,
        skipped: None,
    }
}

fn validation(i: &str, kind: ValidationKind, attempt: i64, ok: bool) -> Validation {
    Validation {
        id: attempt * 10 + kind as i64,
        issue_id: id(i),
        run_id: Some(format!("run-{i}")),
        kind,
        attempt,
        head: Some("abc1234def".into()),
        started_at: "2026-11-06T11:50:00Z".into(),
        finished_at: "2026-11-06T11:55:00Z".into(),
        ok,
        note: (!ok).then(|| "gate `test` failed".into()),
        gates: vec![
            gate("fmt", true, ""),
            gate("test", ok, "running 3 tests\nboom in the orchard"),
        ],
    }
}

/// asf-1 is being verified, asf-2 is queued, asf-3 merged today.
fn timeline() -> Snapshot {
    let mut s = desk(vec![
        issue("asf-1", "One", Status::Validating),
        issue("asf-2", "Two", Status::Validating),
        issue("asf-3", "Three", Status::Done),
    ]);
    let run = run_at("asf-1", RunState::Verifying, "2026-11-06T11:00:00Z");
    s.runs.push(run.clone());
    s.all_runs.push(run);
    s.queue = vec![merge_item(
        1,
        "asf-2",
        MergeState::Queued,
        None,
        "2026-11-06T11:40:00Z",
    )];
    s.merged_today = vec![merge_item(
        2,
        "asf-3",
        MergeState::Merged,
        None,
        "2026-11-06T11:30:00Z",
    )];
    s.validations.insert(
        id("asf-3"),
        vec![
            validation("asf-3", ValidationKind::Merge, 1, true),
            validation("asf-3", ValidationKind::Verify, 1, true),
        ],
    );
    s.gate_live = Some(GateLive {
        kind: "verify".into(),
        issue: id("asf-1"),
        gates: vec!["fmt".into(), "test".into()],
        started_at: "2026-11-06T11:58:00Z".into(),
        gate: "test".into(),
        gate_started_at: "2026-11-06T11:59:00Z".into(),
        finished: vec![],
        tail: String::new(),
        updated_at: NOW.into(),
    });
    s.derive();
    s
}

/// `timeline` with the verification of asf-1 over and red, the run in `state`.
fn red(state: RunState) -> Snapshot {
    let mut s = timeline();
    s.gate_live = None;
    s.runs.clear();
    s.all_runs.clear();
    let run = run_at("asf-1", state, "2026-11-06T11:00:00Z");
    if !run.state.is_terminal() {
        s.runs.push(run.clone());
    }
    s.all_runs.push(run);
    s.validations.insert(
        id("asf-1"),
        vec![validation("asf-1", ValidationKind::Verify, 2, false)],
    );
    s.derive();
    s
}

fn view(s: Snapshot) -> App {
    let mut a = App::new(s);
    a.view = View::Queue;
    a
}

fn screen(a: &App) -> String {
    render_to_text(a, 140, 50)
}

fn row<'a>(t: &'a str, needle: &str) -> &'a str {
    t.lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?}:\n{t}"))
}

/// What the footer says after `c`.
fn said(a: &mut App, c: char) -> String {
    a.status = None;
    a.handle_key(key(c));
    a.status.clone().unwrap_or_default()
}

/// Selects the row of `issue` with `j`.
fn select(a: &mut App, issue: &str) {
    for _ in 0..10 {
        if a.selected_issue().is_some_and(|i| i.as_str() == issue) {
            return;
        }
        a.handle_key(key('j'));
    }
    panic!("{issue} is not a row");
}

fn press(a: &mut App, c: KeyCode) -> Action {
    a.handle_key(code(c))
}

#[test]
fn a_task_being_verified_is_a_row_with_a_verify_stage_and_the_gate_in_flight() {
    let t = screen(&view(timeline()));
    assert!(t.contains("IN THE QUEUE (2)"), "{t}");
    let header = row(&t, "IN THE QUEUE");
    assert!(
        header.find("verify").unwrap() < header.find("rebase").unwrap(),
        "{header}"
    );
    assert!(row(&t, "feat/asf-1 ").contains("⠋ running"), "{t}");
    assert!(t.contains("gate test running 1 min"), "{t}");
}

#[test]
fn a_task_waiting_for_the_gate_slot_is_a_row_too() {
    let mut s = timeline();
    s.gate_live = None;
    s.runs[0].state = RunState::Finishing;
    s.all_runs[0].state = RunState::Finishing;
    let t = screen(&view(s));
    assert!(row(&t, "feat/asf-1 ").contains('○'), "{t}");
    assert!(t.contains("waiting for the gate slot"), "{t}");
}

#[test]
fn a_failed_verification_stays_with_its_attempt_number_until_the_next_one() {
    let t = screen(&view(red(RunState::Failed)));
    assert!(row(&t, "feat/asf-1 ").contains("✗ test"), "{t}");
    assert!(t.contains("verification failed · attempt 2"), "{t}");
    assert!(t.contains("you must act"), "{t}");
    // the next attempt replaces it
    let mut next = red(RunState::Verifying);
    next.derive();
    let t = screen(&view(next));
    assert!(!t.contains("verification failed"), "{t}");
    assert!(row(&t, "feat/asf-1 ").contains("⠋ running"), "{t}");
}

#[test]
fn a_sent_back_verification_says_the_worker_is_on_it() {
    let t = screen(&view(red(RunState::Working)));
    assert!(t.contains("sent back to the worker · attempt 2"), "{t}");
    assert!(t.contains("you have nothing to do"), "{t}");
}

/// asf-2 failed because its review asked for changes; its run is `state` (`None`: the run is over).
fn changes(state: Option<RunState>) -> Snapshot {
    let mut s = timeline();
    s.gate_live = None;
    s.runs.clear();
    s.all_runs.clear();
    if let Some(state) = state {
        let run = run_at("asf-2", state, "2026-11-06T11:00:00Z");
        s.runs.push(run.clone());
        s.all_runs.push(run);
    }
    s.queue = vec![merge_item(
        1,
        "asf-2",
        MergeState::Failed,
        Some("review asks for changes on feat/asf-2:\n- x"),
        "2026-11-06T11:40:00Z",
    )];
    s.review_required = true;
    s.review_max_rounds = 3;
    s.derive();
    s
}

/// The newest verdict of asf-2 asked for changes, `rounds` times so far.
fn used_up(s: &mut Snapshot, rounds: usize) {
    s.changes_rounds.insert(id("asf-2"), rounds);
    s.verdicts.insert(
        id("asf-2"),
        Comment {
            id: 1,
            issue_id: id("asf-2"),
            author: "agent:asf-9".into(),
            kind: CommentType::Decision,
            to_lane: "human".into(),
            body: "changes:\n- x".into(),
            reply_to: None,
            resolved_at: None,
            created_at: NOW.into(),
        },
    );
}

#[test]
fn changes_sent_to_the_worker_ask_nothing_of_the_owner() {
    let mut a = view(changes(Some(RunState::Working)));
    let t = screen(&a);
    assert!(
        t.contains("the worker is fixing it; you have nothing to do"),
        "{t}"
    );
    assert!(!t.contains("r retry after a fix"), "{t}");
    assert!(!t.contains("v verify the run again"), "{t}");
    assert!(said(&mut a, 'r').contains("fixing"));
    assert!(said(&mut a, 'v').contains("fixing"));
}

#[test]
fn changes_nobody_works_on_say_that_the_owner_must_act_and_how() {
    let t = screen(&view(changes(None)));
    assert!(t.contains("you must act: no worker is on it"), "{t}");
    assert!(t.contains("r retry after a fix"), "{t}");

    let mut limit = changes(None);
    limit.events.push(Event {
        seq: 1,
        ts: NOW.into(),
        kind: crate::tui::snapshot::REVIEW_STARTED.into(),
        issue_id: Some(id("asf-2")),
        run_id: None,
        actor: None,
        payload: serde_json::json!({ "round": 3 }),
    });
    used_up(&mut limit, 3);
    limit.derive();
    let t = screen(&view(limit));
    // r alone would only block the item again
    assert!(t.contains("you must act: e gives round 4 of 3+1"), "{t}");

    let mut stopped = changes(Some(RunState::Working));
    stopped.serve = Some(LoopInfo::new(LoopState::NeverStarted, ServeMode::Dispatch));
    let t = screen(&view(stopped));
    assert!(t.contains("you must act: klobuk serve is not running"), "{t}");

    let t = screen(&view(changes(Some(RunState::Blocked))));
    assert!(t.contains("you must act: the worker waits for you"), "{t}");
}

#[test]
fn a_merged_row_says_the_review_is_done() {
    let mut s = timeline();
    s.events.push(Event {
        seq: 1,
        ts: NOW.into(),
        kind: "merge.review_approved".into(),
        issue_id: Some(id("asf-3")),
        run_id: None,
        actor: None,
        payload: serde_json::json!({}),
    });
    let t = screen(&view(s));
    assert!(row(&t, "✓ asf-3").contains("review approved"), "{t}");
}

#[test]
fn the_history_lists_validations_newest_first_and_one_opens_to_its_gates_and_tails() {
    let mut a = view(timeline());
    select(&mut a, "asf-3");
    a.handle_key(key('H'));
    let t = screen(&a);
    let merge = t.find("merge · attempt 1").unwrap();
    let verify = t.find("verify · attempt 1").unwrap();
    assert!(merge < verify, "{t}");
    assert!(!t.contains("boom in the orchard"), "{t}");
    // the first validation opens
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    let t = screen(&a);
    assert!(row(&t, "[x] gate test").contains("41 s"), "{t}");
    assert!(t.contains("boom in the orchard"), "{t}");
    assert!(row(&t, "[x] gate test").contains("reruns 1"), "{t}");
}

#[test]
fn a_task_without_a_record_says_so() {
    let mut a = view(timeline());
    select(&mut a, "asf-2");
    a.handle_key(key('H'));
    assert!(screen(&a).contains("no validation recorded"));
}

// The state x key table of the Queue view. Every cell that does something is pinned here; `r`, `v`, `o`
// and `f` of a queue row keep the tests of `queue.rs`.

#[test]
fn keys_with_no_row_selected_do_nothing() {
    let mut a = view(desk(vec![]));
    for c in [KeyCode::Enter, KeyCode::Esc, KeyCode::Up, KeyCode::Down] {
        assert_eq!(press(&mut a, c), Action::None);
    }
    for c in ['H', 'r', 'v', 'o', 'f'] {
        assert_eq!(a.handle_key(key(c)), Action::None, "{c}");
    }
}

#[test]
fn keys_of_a_row_in_verification() {
    let mut a = view(timeline());
    select(&mut a, "asf-1");
    // Enter opens the steps of the verification, the running gate opens its live output
    press(&mut a, KeyCode::Enter);
    let t = screen(&a);
    assert!(row(&t, "gate test").contains("running"), "{t}");
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    assert!(
        matches!(a.mode(), Mode::Gate { .. }),
        "the live gate window is open"
    );
    a.handle_key(code(KeyCode::Esc));
    // Esc folds them
    press(&mut a, KeyCode::Esc);
    assert!(!screen(&a).contains("gate fmt"));
    // H opens the history, o the live gate, v and r only say why not
    a.handle_key(key('H'));
    assert!(screen(&a).contains("no validation recorded"));
    a.handle_key(key('H'));
    a.handle_key(key('o'));
    assert!(
        matches!(a.mode(), Mode::Gate { .. }),
        "o opens the live gate window"
    );
    a.handle_key(code(KeyCode::Esc));
    assert!(!said(&mut a, 'r').is_empty());
    assert!(!said(&mut a, 'v').is_empty());
    assert!(!said(&mut a, 'f').is_empty());
    // up moves to the queue row
    press(&mut a, KeyCode::Up);
    assert_eq!(a.selected_issue().unwrap().as_str(), "asf-2");
}

#[test]
fn keys_of_a_failed_verification_row() {
    let mut a = view(red(RunState::Failed));
    select(&mut a, "asf-1");
    assert_eq!(a.handle_key(key('v')), Action::Verify(id("asf-1")));
    a.handle_key(key('o'));
    assert!(
        matches!(a.mode(), Mode::Comment { .. }),
        "o opens the output of the failed run"
    );
    a.handle_key(code(KeyCode::Esc));
    press(&mut a, KeyCode::Enter);
    let t = screen(&a);
    assert!(row(&t, "gate test").contains("failed"), "{t}");
    // Enter on a finished gate opens its output
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    assert!(
        matches!(a.mode(), Mode::Comment { .. }),
        "the output window is open"
    );
    press(&mut a, KeyCode::Esc);
    // Esc folds the steps, H opens and closes the history, r and f only say why not
    press(&mut a, KeyCode::Esc);
    assert!(!screen(&a).contains("gate fmt"));
    a.handle_key(key('H'));
    assert!(screen(&a).contains("verify · attempt 2"));
    a.handle_key(key('H'));
    assert!(!screen(&a).contains("▸ verify · attempt 2"));
    assert!(said(&mut a, 'r').contains("nothing to retry"));
    assert!(said(&mut a, 'f').contains("no reviewer"));
}

#[test]
fn keys_of_a_queue_row_and_a_merged_row() {
    let mut a = view(timeline());
    // queue row: Enter opens its steps, Esc folds them, H opens the history
    assert_eq!(a.selected_issue().unwrap().as_str(), "asf-2");
    press(&mut a, KeyCode::Enter);
    assert!(screen(&a).contains("rebase onto main"));
    press(&mut a, KeyCode::Esc);
    assert!(!screen(&a).contains("rebase onto main"));
    a.handle_key(key('H'));
    assert!(screen(&a).contains("no validation recorded"));
    press(&mut a, KeyCode::Esc);
    assert!(!screen(&a).contains("no validation recorded"));
    // merged row: Enter and H open the history, Esc closes it
    select(&mut a, "asf-3");
    press(&mut a, KeyCode::Enter);
    assert!(screen(&a).contains("verify · attempt 1"));
    press(&mut a, KeyCode::Esc);
    assert!(!screen(&a).contains("verify · attempt 1"));
    assert!(!said(&mut a, 'r').is_empty());
    assert!(!said(&mut a, 'v').is_empty());
    assert!(!said(&mut a, 'f').is_empty());
    assert!(!said(&mut a, 'o').is_empty());
    press(&mut a, KeyCode::Up);
    assert_eq!(a.selected_issue().unwrap().as_str(), "asf-1");
}

#[test]
fn keys_of_the_open_list_and_of_one_open_validation() {
    let mut a = view(timeline());
    select(&mut a, "asf-3");
    a.handle_key(key('H'));
    // list: up and down walk the validations, Enter opens the one under the cursor
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    let t = screen(&a);
    assert!(
        t.find("verify · attempt 1").unwrap() < t.find("[x] gate test").unwrap(),
        "{t}"
    );
    // open validation: H would close the whole history; down reaches its gates, Enter opens the whole output of one
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    assert!(
        matches!(a.mode(), Mode::Comment { .. }),
        "the output window is open"
    );
    a.handle_key(code(KeyCode::Esc));
    // Esc closes the validation, then the list, then nothing
    press(&mut a, KeyCode::Esc);
    let t = screen(&a);
    assert!(
        !t.contains("[x] gate test") && t.contains("verify · attempt 1"),
        "{t}"
    );
    press(&mut a, KeyCode::Esc);
    assert!(!screen(&a).contains("verify · attempt 1"));
    assert_eq!(press(&mut a, KeyCode::Esc), Action::None);
    // l opens a validation, h closes it and then the list, H closes all of it at once
    a.handle_key(key('H'));
    press(&mut a, KeyCode::Down);
    a.handle_key(key('l'));
    assert!(screen(&a).contains("[x] gate test"));
    a.handle_key(key('H'));
    assert!(!screen(&a).contains("attempt 1"));
    a.handle_key(key('H'));
    press(&mut a, KeyCode::Down);
    a.handle_key(key('l'));
    a.handle_key(key('h'));
    assert!(!screen(&a).contains("[x] gate test"));
    a.handle_key(key('h'));
    assert!(!screen(&a).contains("attempt 1"));
}

/// The review rounds of asf-2 are used up and the queue blocked the item.
fn limit_blocked(max: u32) -> Snapshot {
    let mut s = changes(None);
    s.queue[0].state = MergeState::Blocked;
    s.queue[0].last_error = Some(
        "3 review round(s) ended in `changes` and [review] max_rounds is 3; no further reviewer is started"
            .into(),
    );
    s.review_max_rounds = max;
    used_up(&mut s, 3);
    s.events.push(Event {
        seq: 1,
        ts: NOW.into(),
        kind: crate::tui::snapshot::REVIEW_STARTED.into(),
        issue_id: Some(id("asf-2")),
        run_id: None,
        actor: None,
        payload: serde_json::json!({ "round": 3 }),
    });
    s.derive();
    s
}

#[test]
fn an_item_blocked_at_the_round_limit_offers_the_extra_round_first() {
    let t = screen(&view(limit_blocked(3)));
    assert!(t.contains("you must act: e gives round 4 of 3+1"), "{t}");
    // once raised, the fix and r are what is left
    let t = screen(&view(limit_blocked(4)));
    assert!(t.contains("you must act: no worker is on it"), "{t}");
}

#[test]
fn a_sent_back_verification_with_the_loop_stopped_asks_the_owner() {
    let mut s = red(RunState::Working);
    s.serve = Some(LoopInfo::new(LoopState::NeverStarted, ServeMode::Dispatch));
    let t = screen(&view(s));
    assert!(
        t.contains("you must act: klobuk serve is not running; press S"),
        "{t}"
    );
    assert!(!t.contains("you have nothing to do"), "{t}");
}

#[test]
fn keys_of_a_sent_back_verification_row() {
    let mut a = view(red(RunState::Working));
    select(&mut a, "asf-1");
    press(&mut a, KeyCode::Enter);
    assert!(screen(&a).contains("gate fmt"));
    press(&mut a, KeyCode::Esc);
    assert!(!screen(&a).contains("gate fmt"));
    a.handle_key(key('H'));
    assert!(screen(&a).contains("verify · attempt 2"));
    press(&mut a, KeyCode::Esc);
    assert!(said(&mut a, 'r').contains("nothing to retry"));
    assert!(said(&mut a, 'v').contains("fixing"));
    a.handle_key(key('o'));
    assert!(
        matches!(a.mode(), Mode::Comment { .. }),
        "the output of the red run"
    );
}

#[test]
fn enter_on_a_finished_gate_of_a_verification_in_flight_opens_its_output() {
    let mut s = timeline();
    s.gate_live.as_mut().unwrap().finished = vec![crate::worker::LiveGate {
        name: "fmt".into(),
        ok: true,
        duration_ms: 2_000,
        tail: "all formatted".into(),
    }];
    let mut a = view(s);
    select(&mut a, "asf-1");
    press(&mut a, KeyCode::Enter);
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    assert!(
        matches!(a.mode(), Mode::Comment { .. }),
        "the output window is open"
    );
    assert!(screen(&a).contains("all formatted"));
}

#[test]
fn enter_closes_the_list_without_a_cursor_and_a_validation_on_its_own_line() {
    let mut a = view(timeline());
    select(&mut a, "asf-3");
    a.handle_key(key('H'));
    press(&mut a, KeyCode::Enter);
    assert!(!screen(&a).contains("attempt 1"));
    a.handle_key(key('H'));
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    assert!(screen(&a).contains("[x] gate test"));
    press(&mut a, KeyCode::Enter);
    let t = screen(&a);
    assert!(
        !t.contains("[x] gate test") && t.contains("merge · attempt 1"),
        "{t}"
    );
}

#[test]
fn down_from_the_last_line_of_the_list_reaches_the_next_row() {
    let mut s = timeline();
    s.validations.insert(
        id("asf-2"),
        vec![validation("asf-2", ValidationKind::Verify, 1, true)],
    );
    let mut a = view(s);
    a.handle_key(key('H'));
    press(&mut a, KeyCode::Down);
    assert_eq!(a.selected_issue().unwrap().as_str(), "asf-2");
    press(&mut a, KeyCode::Down);
    assert_eq!(a.selected_issue().unwrap().as_str(), "asf-1");
}

#[test]
fn the_action_keys_work_as_on_the_row_while_the_history_is_open() {
    let mut a = view(timeline());
    select(&mut a, "asf-3");
    a.handle_key(key('H'));
    press(&mut a, KeyCode::Down);
    for open in [false, true] {
        if open {
            press(&mut a, KeyCode::Enter);
        }
        assert!(said(&mut a, 'r').contains("merged"));
        assert!(said(&mut a, 'v').contains("merged"));
        assert!(said(&mut a, 'o').contains("no gate output"));
        assert!(said(&mut a, 'f').contains("no reviewer"));
        assert!(screen(&a).contains("merge · attempt 1"));
    }
    let mut a = view(red(RunState::Failed));
    select(&mut a, "asf-1");
    a.handle_key(key('H'));
    assert_eq!(a.handle_key(key('v')), Action::Verify(id("asf-1")));
}

#[test]
fn a_new_record_does_not_move_the_open_validation() {
    let mut a = view(timeline());
    select(&mut a, "asf-3");
    a.handle_key(key('H'));
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    let mut next = timeline();
    next.validations
        .get_mut(&id("asf-3"))
        .unwrap()
        .insert(0, validation("asf-3", ValidationKind::Main, 1, true));
    a.snap = next;
    let t = screen(&a);
    assert!(row(&t, "verify · attempt 1").contains('▾'), "{t}");
    assert!(row(&t, "merge · attempt 1").contains('▸'), "{t}");
    // the cursor is still on it: Enter closes it
    press(&mut a, KeyCode::Enter);
    assert!(!screen(&a).contains("[x] gate test"));
}

#[test]
fn a_skipped_gate_of_a_validation_is_neither_red_nor_passed() {
    let mut s = red(RunState::Failed);
    let v = &mut s.validations.get_mut(&id("asf-1")).unwrap()[0];
    v.gates.insert(
        0,
        GateResult::skipped("web", "no changed file matches its paths: web/**"),
    );
    s.derive();
    let mut a = view(s);
    select(&mut a, "asf-1");
    let t = render_to_text(&a, 80, 40);
    // the row names the gate that failed, not the one before it that did not run
    assert!(row(&t, "asf-1").contains("✗ test"), "{t}");
    a.handle_key(key('H'));
    a.handle_key(code(KeyCode::Down));
    a.handle_key(code(KeyCode::Enter));
    let t = render_to_text(&a, 80, 40);
    let web = row(&t, "gate web");
    assert!(web.contains("[-] gate web") && web.contains("skipped"), "{t}");
    assert!(row(&t, "gate fmt").contains("[x] gate fmt"), "{t}");
    assert!(row(&t, "gate test").contains("[!] gate test"), "{t}");
}
