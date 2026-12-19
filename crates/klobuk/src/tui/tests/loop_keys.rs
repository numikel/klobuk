//! Starting, stopping and focusing the loop from the TUI: the table of state x key (`S` start, `X`
//! stop, `L` the loop's pane, `Enter`, `Esc`), and where the header and the Now view say the loop runs.

use super::*;
use crate::tui::app::TUI_STOP_REASON;
use crate::tui::snapshot::LoopInfo;
use klobuk_store::serve_pulse::{LoopState, PulseWait, ServeMode};

const PID: u32 = 4242;
const WS: &str = "w9";

fn running(waiting: Vec<PulseWait>) -> LoopState {
    LoopState::Running {
        mode: ServeMode::Dispatch,
        age_s: 4,
        waiting,
        paused: None,
    }
}

fn stopped(reason: &str) -> LoopState {
    LoopState::Stopped {
        reason: Some(reason.into()),
        age_s: 38 * 60,
        ticks: 12,
        max_ticks: None,
    }
}

/// A loop with a pulse, run in the Herdr workspace [`WS`].
fn with_loop(mut s: Snapshot, state: LoopState) -> Snapshot {
    let mut info = LoopInfo::new(state, ServeMode::Dispatch);
    info.pid = Some(PID);
    info.workspace_id = Some(WS.into());
    info.pane_id = Some("w9:p1".into());
    s.serve = Some(info);
    s.derive();
    s
}

fn never(mut s: Snapshot) -> Snapshot {
    s.serve = Some(LoopInfo::new(LoopState::NeverStarted, ServeMode::Dispatch));
    s.derive();
    s
}

/// Nothing runs, nothing is queued, nothing waits.
fn quiet() -> Snapshot {
    desk(Vec::new())
}

fn now_app(s: Snapshot) -> App {
    App::new(s)
}

/// What the key did: the action for the event loop, the status line and the open window.
fn press(s: Snapshot, k: KeyEvent) -> (Action, String, Mode) {
    let mut a = now_app(s);
    let action = a.handle_key(k);
    (action, a.status.clone().unwrap_or_default(), a.mode().clone())
}

fn is_reason_input(mode: &Mode) -> bool {
    matches!(
        mode,
        Mode::Input {
            buf,
            target: InputTarget::StopReason,
            ..
        } if buf == TUI_STOP_REASON
    )
}

/// Every key of the table that must do nothing: no action, no window.
fn silent(s: &Snapshot, keys: &[KeyEvent]) {
    for k in keys {
        let (action, _, mode) = press(s.clone(), *k);
        assert_eq!((action, mode), (Action::None, Mode::Normal), "{k:?}");
    }
}

#[test]
fn no_loop() {
    let s = never(quiet());
    assert_eq!(press(s.clone(), key('S')).0, Action::StartLoop);
    let (action, status, _) = press(s.clone(), key('X'));
    assert_eq!(action, Action::None);
    assert!(status.contains("not running"), "{status}");
    let (action, status, _) = press(s.clone(), key('L'));
    assert_eq!(action, Action::None);
    assert!(status.contains("no pane"), "{status}");
    let (_, _, mode) = press(s.clone(), code(KeyCode::Enter));
    let Mode::Comment { comment, .. } = mode else {
        panic!("Enter on the loop row explains it: {mode:?}");
    };
    assert!(comment.body.contains("press S"), "{}", comment.body);
    silent(&s, &[code(KeyCode::Esc)]);
}

#[test]
fn loop_running_idle() {
    let s = with_loop(quiet(), running(Vec::new()));
    let (action, status, _) = press(s.clone(), key('S'));
    assert_eq!(action, Action::None);
    assert!(status.contains("already runs"), "{status}");
    let (action, _, mode) = press(s.clone(), key('X'));
    assert_eq!(action, Action::None);
    assert!(is_reason_input(&mode), "nothing in flight, no question: {mode:?}");
    assert_eq!(press(s.clone(), key('L')).0, Action::FocusLoop(WS.into()));
    silent(&s, &[code(KeyCode::Enter), code(KeyCode::Esc)]);
}

#[test]
fn loop_running_with_work_in_flight() {
    let s = with_loop(snapshot(), running(Vec::new()));
    let (action, status, _) = press(s.clone(), key('S'));
    assert_eq!(action, Action::None);
    assert!(status.contains("already runs"), "{status}");
    let (action, _, mode) = press(s.clone(), key('X'));
    assert_eq!(action, Action::None);
    let Mode::Confirm { what, .. } = mode else {
        panic!("work in flight asks first: {mode:?}");
    };
    assert_eq!(what, "stop the loop? left waiting: 1 worker, 1 merge");
    assert_eq!(press(s, key('L')).0, Action::FocusLoop(WS.into()));
}

#[test]
fn loop_stopped_with_a_reason() {
    let s = with_loop(quiet(), stopped("usage limit"));
    assert_eq!(press(s.clone(), key('S')).0, Action::StartLoop);
    let (action, status, _) = press(s.clone(), key('X'));
    assert_eq!(action, Action::None);
    assert!(status.contains("not running"), "{status}");
    // its pane still holds the output of the loop that stopped
    assert_eq!(press(s.clone(), key('L')).0, Action::FocusLoop(WS.into()));
    let (_, _, mode) = press(s.clone(), code(KeyCode::Enter));
    assert!(matches!(mode, Mode::Comment { .. }), "{mode:?}");
    silent(&s, &[code(KeyCode::Esc)]);
}

#[test]
fn loop_waiting_for_the_owner() {
    let wait = PulseWait {
        issue: "asf-7".into(),
        what: "question".into(),
        reason: String::new(),
    };
    let s = with_loop(quiet(), running(vec![wait]));
    let (action, status, _) = press(s.clone(), key('S'));
    assert_eq!(action, Action::None);
    assert!(status.contains("already runs"), "{status}");
    let (_, _, mode) = press(s.clone(), key('X'));
    assert!(is_reason_input(&mode), "{mode:?}");
    assert_eq!(press(s.clone(), key('L')).0, Action::FocusLoop(WS.into()));
    silent(&s, &[code(KeyCode::Enter), code(KeyCode::Esc)]);
}

#[test]
fn herdr_unavailable() {
    let mut down = quiet();
    down.runtime_ok = Some(false);
    let s = never(down.clone());
    let (action, status, _) = press(s.clone(), key('S'));
    assert_eq!(action, Action::None);
    assert!(
        status.contains("Herdr is not available")
            && status.contains("klobuk serve --dispatch")
            && status.contains("separate terminal"),
        "{status}"
    );
    let (action, status, _) = press(s.clone(), key('X'));
    assert_eq!(action, Action::None);
    assert!(status.contains("not running"), "{status}");
    let (action, status, _) = press(s.clone(), key('L'));
    assert_eq!(action, Action::None);
    assert!(status.contains("Herdr is not available"), "{status}");
    let (_, _, mode) = press(s.clone(), code(KeyCode::Enter));
    let Mode::Comment { comment, .. } = mode else {
        panic!("{mode:?}");
    };
    assert!(
        comment.body.contains("klobuk serve --dispatch") && !comment.body.contains("press S"),
        "{}",
        comment.body
    );
    silent(&s, &[code(KeyCode::Esc)]);
    // the stop goes through a file, so a loop started in a terminal stops without Herdr
    let (_, _, mode) = press(with_loop(down, running(Vec::new())), key('X'));
    assert!(is_reason_input(&mode), "{mode:?}");
}

#[test]
fn the_stop_confirmation_open() {
    let s = with_loop(snapshot(), running(Vec::new()));
    let open = || {
        let mut a = now_app(s.clone());
        a.handle_key(key('X'));
        a
    };
    for k in [
        key('S'),
        key('X'),
        key('L'),
        code(KeyCode::Enter),
        code(KeyCode::Esc),
    ] {
        let mut a = open();
        assert_eq!(a.handle_key(k), Action::None, "{k:?}");
        assert_eq!(a.mode(), &Mode::Normal, "{k:?} cancels");
    }
    let mut a = open();
    assert_eq!(a.handle_key(key('y')), Action::None);
    assert!(is_reason_input(a.mode()), "{:?}", a.mode());
}

#[test]
fn the_reason_is_sent_with_the_stop_and_esc_keeps_the_loop() {
    let s = with_loop(quiet(), running(Vec::new()));
    let open = || {
        let mut a = now_app(s.clone());
        a.handle_key(key('X'));
        a
    };
    let mut a = open();
    assert_eq!(
        a.handle_key(code(KeyCode::Enter)),
        Action::StopLoop(TUI_STOP_REASON.into())
    );
    let mut a = open();
    a.handle_key(ctrl('u'));
    for c in "SXL 85%".chars() {
        a.handle_key(key(c));
    }
    assert_eq!(
        a.handle_key(code(KeyCode::Enter)),
        Action::StopLoop("SXL 85%".into())
    );
    let mut a = open();
    a.handle_key(ctrl('u'));
    assert_eq!(
        a.handle_key(code(KeyCode::Enter)),
        Action::StopLoop(TUI_STOP_REASON.into()),
        "a cleared line is the default, never no reason"
    );
    let mut a = open();
    assert_eq!(a.handle_key(code(KeyCode::Esc)), Action::None);
    assert_eq!(a.mode(), &Mode::Normal);
}

#[test]
fn a_loop_that_is_stopping_or_starting_is_not_asked_twice() {
    let mut s = with_loop(quiet(), running(Vec::new()));
    s.serve.as_mut().unwrap().stopping = Some("usage limit".into());
    let (action, status, mode) = press(s, key('X'));
    assert_eq!((action, mode), (Action::None, Mode::Normal));
    assert!(status.contains("already stopping"), "{status}");

    let mut a = now_app(never(quiet()));
    a.loop_started("w12".into());
    assert_eq!(a.handle_key(key('S')), Action::None);
    let status = a.status.clone().unwrap_or_default();
    assert!(status.contains("starting") && status.contains("w12"), "{status}");
    // until the pulse shows it, the pane to look at is the one just made
    assert_eq!(a.handle_key(key('L')), Action::FocusLoop("w12".into()));
    a.advance(ms(0));
    a.advance(ms(31_000));
    let status = a.status.clone().unwrap_or_default();
    assert!(status.contains("has not started"), "{status}");
    assert_eq!(a.handle_key(key('S')), Action::StartLoop);
}

#[test]
fn a_started_loop_ends_the_wait_for_it() {
    let mut a = now_app(never(quiet()));
    a.loop_started("w12".into());
    a.replace(with_loop(quiet(), running(Vec::new())));
    a.advance(ms(0));
    a.advance(ms(31_000));
    assert_eq!(a.status, None);
}

#[test]
fn the_header_and_the_now_view_say_where_the_loop_runs_and_in_which_mode() {
    let a = now_app(with_loop(quiet(), running(Vec::new())));
    let text = render_to_text(&a, 120, 30);
    assert!(
        line_of(&text, 0).contains("loop ok 4 s (dispatch, herdr)"),
        "{text}"
    );
    assert!(
        text.contains("LOOP  dispatch · Herdr pane w9:p1 · L focus · X stop"),
        "{text}"
    );

    let mut terminal = with_loop(quiet(), running(Vec::new()));
    let info = terminal.serve.as_mut().unwrap();
    info.workspace_id = None;
    info.pane_id = None;
    info.mode = ServeMode::Observe;
    info.state = LoopState::Running {
        mode: ServeMode::Observe,
        age_s: 4,
        waiting: Vec::new(),
        paused: None,
    };
    let text = render_to_text(&now_app(terminal), 120, 30);
    assert!(line_of(&text, 0).contains("loop observe (terminal)"), "{text}");
    assert!(
        text.contains("LOOP  observe · a terminal outside Herdr (pid 4242) · X stop"),
        "{text}"
    );
}

#[test]
fn a_stop_shows_its_reason_in_the_header_and_the_now_row() {
    let reason = "usage limit: 5-hour window at 85%";
    let a = now_app(with_loop(quiet(), stopped(reason)));
    let text = render_to_text(&a, 140, 30);
    assert!(
        line_of(&text, 0).contains(&format!("LOOP STOPPED 38 min: {reason}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("the loop stopped 38 min ago: {reason}")),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "LOOP  stopped: {reason} · it ran dispatch in Herdr pane w9:p1 · L focus · S start"
        )),
        "{text}"
    );
    // the narrowest terminal still shows the whole reason
    let narrow = render_to_text(&a, 80, 30);
    assert!(narrow.contains(&format!("LOOP  stopped: {reason}")), "{narrow}");
    // a narrow terminal cuts the reason, never the count behind it
    let mut busy = with_loop(blocked_snapshot(), stopped(reason));
    busy.derive();
    let text = render_to_text(&now_app(busy), 118, 30);
    let head = line_of(&text, 0);
    assert!(
        head.contains("LOOP STOPPED 38 min: usage") && head.contains("…") && head.contains("waiting"),
        "{text}"
    );
}

#[test]
fn a_stopping_loop_says_so() {
    let mut s = with_loop(quiet(), running(Vec::new()));
    s.serve.as_mut().unwrap().stopping = Some("usage limit".into());
    let text = render_to_text(&now_app(s), 120, 30);
    assert!(line_of(&text, 0).contains("loop stopping"), "{text}");
    assert!(text.contains("LOOP  stopping: usage limit"), "{text}");
}

#[test]
fn what_is_left_waiting_names_the_gate_run_that_finishes_first() {
    let mut s = snapshot();
    s.queue[0].state = MergeState::Gating;
    s.gate_live = Some(crate::worker::GateLive {
        kind: "merge".into(),
        issue: id("asf-1"),
        gates: vec!["test".into()],
        started_at: s.now.clone(),
        gate: "test".into(),
        gate_started_at: s.now.clone(),
        finished: Vec::new(),
        tail: String::new(),
        updated_at: s.now.clone(),
    });
    assert_eq!(
        s.left_waiting().as_deref(),
        Some("left waiting: 1 worker; the gate run of asf-1 finishes first")
    );
    assert_eq!(quiet().left_waiting(), None);
    let mut blocked = blocked_snapshot();
    blocked.queue.clear();
    assert_eq!(
        blocked.left_waiting(),
        None,
        "a blocked worker waits for you, not for the loop"
    );
}

#[test]
fn the_brakes_own_pause_is_a_pause_with_its_reset_time_never_a_stop() {
    let line = "paused for usage limits: 5-hour window 93% used, resumes at 14:05";
    let state = LoopState::Running {
        mode: ServeMode::Dispatch,
        age_s: 4,
        waiting: Vec::new(),
        paused: Some(line.into()),
    };
    let text = render_to_text(&now_app(with_loop(quiet(), state)), 120, 30);
    assert!(
        line_of(&text, 0).contains("loop paused (dispatch, herdr)"),
        "{text}"
    );
    assert!(line_of(&text, 1).contains("resumes at 14:05"), "{text}");
    assert!(
        text.contains("LOOP  dispatch, paused for usage limits · Herdr pane w9:p1"),
        "{text}"
    );
    assert!(!text.to_lowercase().contains("stopped"), "{text}");
}
