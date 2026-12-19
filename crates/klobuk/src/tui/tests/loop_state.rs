//! The loop's pulse in the TUI: the header segment, the banner under the tabs and the first NEEDS YOU
//! row of the Now view.

use super::*;
use crate::ctx::LimitsLine;
use crate::tui::snapshot::LoopInfo;
use klobuk_store::serve_pulse::{LoopState, PulseWait, ServeMode};

fn with_loop(mut s: Snapshot, state: LoopState, mode: ServeMode) -> Snapshot {
    s.serve = Some(LoopInfo::new(state, mode));
    s
}

fn running(mode: ServeMode, age_s: i64) -> LoopState {
    LoopState::Running {
        mode,
        age_s,
        waiting: Vec::new(),
        paused: None,
    }
}

/// A loop that is alive and idle: it waits for the owner on `what`.
fn waiting(what: &[(&str, &str)]) -> LoopState {
    LoopState::Running {
        mode: ServeMode::Dispatch,
        age_s: 4,
        waiting: what
            .iter()
            .map(|(issue, what)| PulseWait {
                issue: (*issue).into(),
                what: (*what).into(),
                reason: String::new(),
            })
            .collect(),
        paused: None,
    }
}

fn stopped(reason: Option<&str>, age_s: i64) -> LoopState {
    LoopState::Stopped {
        reason: reason.map(Into::into),
        age_s,
        ticks: 633,
        max_ticks: Some(633),
    }
}

fn app_on(view: View, s: Snapshot) -> App {
    let mut a = App::new(s);
    a.view = view;
    a
}

fn header(a: &App) -> String {
    line_of(&render_to_text(a, 100, 30), 0)
}

#[test]
fn the_header_shows_a_fresh_loop_dim_with_its_age() {
    let s = with_loop(snapshot(), running(ServeMode::Dispatch, 12), ServeMode::Dispatch);
    let a = app_on(View::Board, s);
    assert!(
        header(&a).contains("runtime ok · loop ok 12 s · workers"),
        "{}",
        header(&a)
    );
    let (_, m) = cell_style(&a, "klobuk ·", "loop ok 12 s");
    assert!(m.contains(Modifier::DIM), "{m:?}");
}

#[test]
fn the_header_says_the_loop_is_alive_and_waiting_for_you_and_for_what() {
    let one = with_loop(snapshot(), waiting(&[("asf-7", "question")]), ServeMode::Dispatch);
    let a = app_on(View::Board, one);
    assert!(
        header(&a).contains("runtime ok · loop waiting for you: asf-7 question · workers"),
        "{}",
        header(&a)
    );
    let (_, m) = cell_style(&a, "klobuk ·", "loop waiting for you");
    assert!(
        !m.contains(Modifier::DIM),
        "it asks for attention, so it is not dim: {m:?}"
    );
    let many = with_loop(
        snapshot(),
        waiting(&[("asf-7", "worker waits for input"), ("asf-9", "issue blocked")]),
        ServeMode::Dispatch,
    );
    assert!(
        header(&app_on(View::Board, many))
            .contains("loop waiting for you: asf-7 worker waits for input (+1)"),
        "the most urgent first, the rest counted"
    );
}

#[test]
fn a_paused_loop_gets_a_second_header_line_that_says_why() {
    let line = "paused for usage limits: weekly window 93% used, resumes at 03-04 00:00";
    let state = LoopState::Running {
        mode: ServeMode::Dispatch,
        age_s: 4,
        waiting: Vec::new(),
        paused: Some(line.into()),
    };
    let a = app_on(View::Board, with_loop(snapshot(), state, ServeMode::Dispatch));
    // the narrowest terminal the views are laid out for: nothing of the sentence is lost
    let text = render_to_text(&a, 80, 24);
    assert!(
        line_of(&text, 0).contains("runtime ok · loop paused · workers"),
        "{text}"
    );
    assert_eq!(line_of(&text, 1), format!(" {line}"), "{text}");
    assert!(
        line_of(&text, 2).contains("[2] Board"),
        "the tabs move down:\n{text}"
    );
    let (_, m) = cell_style(&a, "paused for usage limits", "weekly");
    assert!(!m.contains(Modifier::DIM), "{m:?}");
}

#[test]
fn the_second_header_line_shows_the_limits_with_their_age_or_says_unknown() {
    for text in [
        "limits: 5-hour 42% · weekly 17% · read 40 s ago (session)",
        "limits: unknown (last reading 12 min old)",
        "limits: unknown (no reading)",
    ] {
        let mut s = with_loop(snapshot(), running(ServeMode::Dispatch, 4), ServeMode::Dispatch);
        s.limits = Some(LimitsLine {
            text: text.into(),
            shorter: Vec::new(),
            age: None,
            source: None,
        });
        let frame = render_to_text(&app_on(View::Board, s), 80, 24);
        assert_eq!(line_of(&frame, 1), format!(" {text}"), "{frame}");
        assert!(line_of(&frame, 2).contains("[2] Board"), "{frame}");
    }
}

#[test]
fn a_paused_header_line_keeps_the_age_and_fits_80_columns() {
    let pause = "paused for usage limits: 5-hour window 93% used, resumes at 14:05";
    let state = LoopState::Running {
        mode: ServeMode::Dispatch,
        age_s: 4,
        waiting: Vec::new(),
        paused: Some(pause.into()),
    };
    let mut s = with_loop(snapshot(), state, ServeMode::Dispatch);
    s.limits = Some(LimitsLine {
        text: "limits: 5-hour 93% · read 2 min ago (probe)".into(),
        shorter: Vec::new(),
        age: Some("2 min".into()),
        source: Some(klobuk_core::limits::Source::Probe),
    });
    let frame = render_to_text(&app_on(View::Board, s), 80, 24);
    let pause = pause.replacen(" window ", " ", 1);
    assert_eq!(
        line_of(&frame, 1),
        format!(" {pause} · 2 min old (probe)"),
        "{frame}"
    );
}

#[test]
fn the_countdowns_fit_the_width_and_the_weekly_one_gives_way_first() {
    let now = 1_000_000;
    let window = |used_percentage, resets_in| {
        Some(klobuk_core::limits::Window {
            used_percentage,
            resets_at: now + resets_in,
            observed_at: now - 40,
            source: klobuk_core::limits::Source::Session,
        })
    };
    let reading = klobuk_core::limits::Reading {
        five_hour: window(69.0, 2 * 3_600 + 5 * 60),
        seven_day: window(30.0, 6 * 86_400 + 8 * 3_600),
    };
    let mut s = with_loop(snapshot(), running(ServeMode::Dispatch, 4), ServeMode::Dispatch);
    s.limits = Some(crate::ctx::limits_line(
        Some(&reading),
        &klobuk_core::config::LimitsCfg::default(),
        now,
        None,
    ));
    let a = app_on(View::Board, s);
    for (width, want) in [
        (
            120,
            " limits: 5-hour 69% (resets in 2 h 05 min) · weekly 30% (resets in 6 d 08 h) · read 40 s ago (session)",
        ),
        (
            94,
            " limits: 5-hour 69% (resets in 2 h 05 min) · weekly 30% (6 d 08 h) · read 40 s ago (session)",
        ),
        (
            84,
            " limits: 5-hour 69% (resets in 2 h 05 min) · weekly 30% · read 40 s ago (session)",
        ),
    ] {
        let frame = render_to_text(&a, width, 24);
        assert_eq!(line_of(&frame, 1), want, "{width}:\n{frame}");
    }
}

#[test]
fn a_pause_line_too_wide_for_the_terminal_drops_a_word_before_the_age() {
    let state = |line: &str| LoopState::Running {
        mode: ServeMode::Dispatch,
        age_s: 4,
        waiting: Vec::new(),
        paused: Some(line.into()),
    };
    for (pause, shown) in [
        (
            "paused for usage limits: weekly window 93% used, resumes at 03-04 00:00",
            "paused for limits: weekly 93% used, resumes at 03-04 00:00 · 2 min",
        ),
        (
            "paused for usage limits until you resume (weekly window 93% used)",
            "paused for limits until you resume (weekly 93% used) · 2 min old",
        ),
    ] {
        let mut s = with_loop(snapshot(), state(pause), ServeMode::Dispatch);
        s.limits = Some(LimitsLine {
            text: "limits: unknown (no reading)".into(),
            shorter: Vec::new(),
            age: Some("2 min".into()),
            source: Some(klobuk_core::limits::Source::Session),
        });
        let frame = render_to_text(&app_on(View::Board, s), 80, 24);
        assert_eq!(line_of(&frame, 1), format!(" {shown} (session)"), "{frame}");
    }
}

#[test]
fn a_waiting_loop_is_alive_so_it_has_no_stopped_banner() {
    let s = with_loop(snapshot(), waiting(&[("asf-7", "question")]), ServeMode::Dispatch);
    assert_eq!(s.loop_notice(), None);
    for view in View::ALL.iter().copied().filter(|v| *v != View::Now) {
        let text = render_to_text(&app_on(view, s.clone()), 120, 30);
        assert!(
            !text.contains("the loop stopped") && !text.contains("LOOP STOPPED"),
            "{view:?}:\n{text}"
        );
    }
}

#[test]
fn the_header_says_observe_when_the_loop_runs_without_dispatch() {
    let s = with_loop(snapshot(), running(ServeMode::Observe, 3), ServeMode::Observe);
    assert!(header(&app_on(View::Board, s)).contains("loop observe"));
}

#[test]
fn the_header_shouts_when_the_loop_stopped_and_names_how_long_ago() {
    let s = with_loop(
        snapshot(),
        stopped(Some("max_ticks"), 14 * 60),
        ServeMode::Dispatch,
    );
    let a = app_on(View::Board, s);
    assert!(header(&a).contains("LOOP STOPPED 14 min"), "{}", header(&a));
    let (_, m) = cell_style(&a, "klobuk ·", "LOOP STOPPED");
    assert!(m.contains(Modifier::BOLD), "bold in colour and without: {m:?}");
    let never = with_loop(snapshot(), LoopState::NeverStarted, ServeMode::Dispatch);
    assert!(header(&app_on(View::Board, never)).contains("loop not running"));
}

#[test]
fn a_snapshot_nobody_loaded_says_nothing_about_the_loop() {
    let a = app_on(View::Board, snapshot());
    assert!(!header(&a).contains("loop"), "{}", header(&a));
    assert!(!render_to_text(&a, 100, 30).contains("the loop"));
}

#[test]
fn every_view_but_now_carries_the_banner_with_the_reason_and_the_fix() {
    let s = with_loop(
        snapshot(),
        stopped(Some("max_ticks"), 14 * 60),
        ServeMode::Dispatch,
    );
    let want =
        "the loop stopped 14 min ago: max_ticks (633) — start it again: press S or run klobuk serve --dispatch";
    for view in View::ALL.iter().copied().filter(|v| *v != View::Now) {
        let a = app_on(view, s.clone());
        let line = line_of(&render_to_text(&a, 120, 30), 2);
        assert!(line.contains(want), "{view:?}: {line:?}");
        assert!(
            line.contains('■'),
            "{view:?}: the banner carries the attention mark"
        );
    }
    // a loop that never ran
    let never = with_loop(snapshot(), LoopState::NeverStarted, ServeMode::Dispatch);
    let line = line_of(&render_to_text(&app_on(View::Board, never), 120, 30), 2);
    assert!(
        line.contains("the loop is not running — start it: press S or run klobuk serve --dispatch"),
        "{line:?}"
    );
}

#[test]
fn a_stopped_observe_loop_does_not_offer_s_as_the_same_thing() {
    // S always starts the loop with --dispatch, which spends money: an owner who only watched must
    // be told so, in the banner and in the window Enter opens
    let s = with_loop(
        snapshot(),
        stopped(Some("max_ticks"), 14 * 60),
        ServeMode::Observe,
    );
    let notice = s.loop_notice().unwrap();
    assert!(
        notice.contains("press S to start it with --dispatch, or run klobuk serve"),
        "{notice}"
    );
    assert!(
        !notice.contains("press S or run"),
        "S is not the same as plain serve: {notice}"
    );
    let explanation = s.loop_explanation().unwrap();
    assert!(
        explanation.contains("press S to start it with --dispatch, or run klobuk serve"),
        "{explanation}"
    );
    // without the runtime there is no S, only the command it was running with
    let mut no_herdr = s.clone();
    no_herdr.runtime_ok = Some(false);
    let notice = no_herdr.loop_notice().unwrap();
    assert!(
        notice.ends_with("run in a separate terminal: klobuk serve"),
        "{notice}"
    );
}

#[test]
fn a_running_loop_has_no_banner() {
    let s = with_loop(snapshot(), running(ServeMode::Dispatch, 5), ServeMode::Dispatch);
    for view in View::ALL {
        let text = render_to_text(&app_on(view, s.clone()), 120, 30);
        assert!(
            !text.contains("the loop is") && !text.contains("the loop stopped"),
            "{view:?}:\n{text}"
        );
    }
}

#[test]
fn what_waits_for_your_answer_outranks_the_loop_banner() {
    let mut s = with_loop(blocked_snapshot(), stopped(None, 600), ServeMode::Dispatch);
    s.derive();
    let line = line_of(&render_to_text(&app_on(View::Board, s), 120, 30), 2);
    assert!(line.contains("asf-2 is waiting for your answer"), "{line:?}");
    assert!(!line.contains("the loop"), "{line:?}");
}

#[test]
fn a_stuck_loop_names_what_it_waits_for() {
    let mut s = blocked_snapshot();
    s.serve = Some(LoopInfo::new(stopped(Some("stuck"), 60), ServeMode::Dispatch));
    s.derive();
    assert_eq!(
        s.loop_notice().as_deref(),
        Some("the loop stopped: stuck (asf-2 waits for your answer)")
    );
}

#[test]
fn the_now_view_lists_the_stopped_loop_as_the_first_needs_you_row() {
    let s = with_loop(
        busy_desk(),
        stopped(Some("max_ticks"), 14 * 60),
        ServeMode::Dispatch,
    );
    let a = app_on(View::Now, s);
    let text = render_to_text(&a, 140, 40);
    let lines: Vec<&str> = text.lines().collect();
    let head = lines.iter().position(|l| l.contains("NEEDS YOU (")).unwrap();
    let count = a.snap.needs_you.len() + 1;
    assert!(
        lines[head].contains(&format!("NEEDS YOU ({count})")),
        "the needs plus the loop: {}",
        lines[head]
    );
    let first = lines[head + 1];
    assert!(first.contains("loop") && first.contains("stopped"), "{first:?}");
    assert!(
        first.contains("max_ticks (633)") && first.contains("Enter explain"),
        "{first:?}"
    );
    assert!(
        first.contains("▸"),
        "the loop row is the selected one at first: {first:?}"
    );
    assert!(
        !text.contains("start it again: klobuk serve --dispatch\n\n"),
        "no banner row on the Now view"
    );
}

#[test]
fn the_selection_walks_the_loop_row_first_and_keys_do_not_leak_to_issue_actions() {
    let s = with_loop(busy_desk(), stopped(None, 900), ServeMode::Dispatch);
    let mut a = app_on(View::Now, s);
    let needs = a.snap.needs_you.len();
    assert_eq!(a.rows(View::Now), needs + 1 + now::running(&a.snap).len());
    assert!(matches!(a.selected_now_row(), Some(now::NowRow::Loop)));
    assert_eq!(a.selected_issue(), None);
    // a, f, v, r, x on the loop row only explain themselves
    for k in ['a', 'f', 'v', 'r', 'x'] {
        a.status = None;
        assert_eq!(a.handle_key(key(k)), Action::None, "{k}");
        let msg = a.status.clone().unwrap_or_default();
        assert!(msg.contains("loop"), "{k}: {msg:?}");
    }
    a.handle_key(key('j'));
    assert!(
        matches!(a.selected_now_row(), Some(now::NowRow::Need(_))),
        "the next row is the first need"
    );
}

#[test]
fn enter_on_the_loop_row_opens_the_explanation() {
    let s = with_loop(
        snapshot(),
        stopped(Some("max_ticks"), 14 * 60),
        ServeMode::Dispatch,
    );
    let mut a = app_on(View::Now, s);
    assert_eq!(a.handle_key(code(KeyCode::Enter)), Action::None);
    let Mode::Comment { comment: c, .. } = a.mode().clone() else {
        panic!("expected a window, got {:?}", a.mode());
    };
    assert!(
        c.body.starts_with("the loop stopped 14 min ago: max_ticks (633)"),
        "{}",
        c.body
    );
    assert!(
        c.body
            .contains("Start it again: press S or run klobuk serve --dispatch"),
        "{}",
        c.body
    );
    assert_eq!(c.author, "klobuk serve");
}

#[test]
fn a_running_loop_adds_no_row_to_the_now_view() {
    let plain = full_desk();
    let with = with_loop(
        plain.clone(),
        running(ServeMode::Dispatch, 4),
        ServeMode::Dispatch,
    );
    assert_eq!(now::rows(&with), now::rows(&plain));
    let text = render_to_text(&app_on(View::Now, with), 140, 40);
    assert!(!text.contains("Enter explain"));
}

#[test]
fn the_header_says_why_a_stopped_worker_waits() {
    let LoopState::Running {
        mut waiting,
        mode,
        age_s,
        paused,
    } = waiting(&[("asf-7", "waits for your reply")])
    else {
        panic!("running");
    };
    waiting[0].reason = "ffmpeg is missing".into();
    let state = LoopState::Running {
        mode,
        age_s,
        waiting,
        paused,
    };
    assert_eq!(
        state.header(),
        "loop waiting for you: asf-7 waits for your reply — ffmpeg is missing"
    );
}
