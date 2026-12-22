//! The window of a permission request: what a worker asks to run, and the owner's answer.
//!
//! | key                  | request gone    | one pending     | several pending | reason input        |
//! |----------------------|-----------------|-----------------|-----------------|---------------------|
//! | y                    | -               | allow once      | allow once      | typed               |
//! | s                    | -               | allow for run   | allow for run   | typed               |
//! | n                    | -               | opens input     | opens input     | typed               |
//! | Enter                | -               | -               | -               | deny (not if empty) |
//! | Esc                  | close           | close           | close           | back to the request |
//! | Up/Down, PgUp/PgDn   | -               | scroll          | scroll          | scroll              |
//! | j/k, g/G, Home/End   | -               | scroll          | scroll          | typed               |
//! | Left/Right, h/l      | a waiting one   | -               | switch          | - (h/l typed)       |

use super::*;

const AT: &str = "2026-11-06T11:50:00Z";

fn request(n: i64, i: &str, input: serde_json::Value) -> Permission {
    Permission {
        id: n,
        issue_id: id(i),
        run_id: format!("run-{i}"),
        tool: "Bash".into(),
        input: input.to_string(),
        state: PermissionState::Pending,
        reason: None,
        covered_by: None,
        asked_at: AT.into(),
        settled_at: None,
    }
}

fn command(n: i64, command: &str) -> Permission {
    request(n, "asf-2", serde_json::json!({ "command": command }))
}

fn waiting(requests: Vec<Permission>) -> Snapshot {
    let mut s = snapshot();
    s.inbox.clear();
    s.permissions = requests;
    s.needs_you = compute_needs(&s);
    s
}

/// An app on the Now view with the window of the first request open.
fn window(requests: Vec<Permission>) -> App {
    let mut a = App::new(waiting(requests));
    assert_eq!(a.handle_key(key('a')), Action::None);
    assert!(matches!(a.mode(), Mode::Permission { .. }), "{:?}", a.mode());
    a
}

fn one() -> App {
    window(vec![command(7, "make orchard")])
}

fn two() -> App {
    window(vec![command(7, "make orchard"), command(9, "make meadow")])
}

fn gone() -> App {
    let mut a = one();
    a.replace(waiting(vec![command(9, "make meadow")]));
    a
}

fn shown(a: &App) -> i64 {
    match a.mode() {
        Mode::Permission { request, .. } => *request,
        other => panic!("not the permission window: {other:?}"),
    }
}

fn typed(a: &App) -> Option<String> {
    match a.mode() {
        Mode::Permission { reason, .. } => reason.clone(),
        other => panic!("not the permission window: {other:?}"),
    }
}

fn closed(a: &App) -> bool {
    matches!(a.mode(), Mode::Normal)
}

fn screen(a: &App) -> String {
    render_to_text(a, 100, 30)
}

#[test]
fn the_request_is_its_own_item_with_the_tool_and_the_input() {
    let s = waiting(vec![command(7, "make orchard")]);
    let need = &s.needs_you[0];
    assert_eq!(need.source, NeedSource::Permission(7));
    assert_eq!(need.label, "permission request");
    let mut a = App::new(s);
    for view in ['1', '4'] {
        a.handle_key(key(view));
        let t = screen(&a);
        assert!(t.to_lowercase().contains("permission"), "view {view}:\n{t}");
        assert!(t.contains("make orchard"), "view {view}:\n{t}");
        assert!(
            !t.contains("BLOCKER") && !t.contains("QUESTION"),
            "view {view}:\n{t}"
        );
    }
}

#[test]
fn every_way_to_answer_the_worker_opens_the_window() {
    // Now, Board, Agents, Inbox: the run is `working` while its hook waits, or `blocked` once the
    // loop saw the prompt
    for state in [RunState::Working, RunState::Blocked] {
        for view in ['1', '2', '3', '4'] {
            let mut s = waiting(vec![command(7, "make orchard")]);
            s.issues.retain(|i| i.id == id("asf-2"));
            s.runs[0].state = state;
            s.needs_you = compute_needs(&s);
            let mut a = App::new(s);
            a.handle_key(key(view));
            if view == '2' {
                a.handle_key(key('j')); // past the epic's header
            }
            a.handle_key(key('a'));
            assert!(
                matches!(a.mode(), Mode::Permission { request: 7, .. }),
                "view {view} {state}: {:?}\n{}",
                a.mode(),
                screen(&a)
            );
        }
    }
}

#[test]
fn the_window_shows_the_tool_the_input_and_the_three_keys() {
    let t = screen(&one());
    for part in [
        "permission request #7",
        "asf-2",
        "tool: Bash",
        "command: make orchard",
        "y  allow this call once",
        "s  allow this exact tool and input for the rest of this run",
        "n  deny with a reason the worker receives",
        "Esc",
    ] {
        assert!(t.contains(part), "{part}:\n{t}");
    }
}

#[test]
fn y_allows_once_and_s_for_the_rest_of_the_run() {
    for mut a in [one(), two()] {
        assert_eq!(a.handle_key(key('y')), Action::Permit(7, PermissionAnswer::Once));
        assert!(closed(&a));
    }
    for mut a in [one(), two()] {
        assert_eq!(
            a.handle_key(key('s')),
            Action::Permit(7, PermissionAnswer::ForRun)
        );
        assert!(closed(&a));
    }
}

#[test]
fn n_asks_for_the_reason_and_enter_sends_it() {
    for mut a in [one(), two()] {
        assert_eq!(a.handle_key(key('n')), Action::None);
        assert_eq!(typed(&a), Some(String::new()));
        assert_eq!(a.handle_key(code(KeyCode::Enter)), Action::None, "no reason");
        assert_eq!(typed(&a), Some(String::new()));
        // the answer keys and the movement letters are text here
        for c in "use ysnjkghl".chars() {
            assert_eq!(a.handle_key(key(c)), Action::None, "{c}");
        }
        assert_eq!(typed(&a).as_deref(), Some("use ysnjkghl"));
        a.handle_key(code(KeyCode::Backspace));
        for k in [KeyCode::Left, KeyCode::Right] {
            a.handle_key(code(k));
        }
        assert_eq!(shown(&a), 7);
        assert!(screen(&a).contains("reason: use ysnjkgh"), "{}", screen(&a));
        assert_eq!(
            a.handle_key(code(KeyCode::Enter)),
            Action::Permit(7, PermissionAnswer::Deny("use ysnjkgh".into()))
        );
        assert!(closed(&a));
    }
}

#[test]
fn esc_leaves_the_reason_first_and_the_window_second_and_enter_approves_nothing() {
    for mut a in [one(), two()] {
        assert_eq!(a.handle_key(code(KeyCode::Enter)), Action::None);
        assert_eq!(shown(&a), 7);
        a.handle_key(key('n'));
        a.handle_key(key('x'));
        assert_eq!(a.handle_key(code(KeyCode::Esc)), Action::None);
        assert_eq!(typed(&a), None);
        assert_eq!(a.handle_key(code(KeyCode::Esc)), Action::None);
        assert!(closed(&a));
    }
}

#[test]
fn left_and_right_switch_between_the_pending_requests() {
    for (next, back) in [(code(KeyCode::Right), code(KeyCode::Left)), (key('l'), key('h'))] {
        let mut a = two();
        assert!(screen(&a).contains("1 of 2"));
        a.handle_key(next);
        assert_eq!(shown(&a), 9);
        let t = screen(&a);
        assert!(t.contains("2 of 2") && t.contains("make meadow"), "{t}");
        a.handle_key(next);
        assert_eq!(shown(&a), 7, "around");
        a.handle_key(back);
        assert_eq!(shown(&a), 9);
        assert_eq!(
            a.handle_key(key('y')),
            Action::Permit(9, PermissionAnswer::Once),
            "the one on screen"
        );
        let mut a = one();
        a.handle_key(next);
        a.handle_key(back);
        assert_eq!(shown(&a), 7);
    }
}

#[test]
fn a_request_that_stopped_waiting_takes_no_answer_and_is_not_swapped_silently() {
    let mut a = gone();
    let t = screen(&a);
    assert!(t.contains("no longer waits") && !t.contains("make meadow"), "{t}");
    for k in [
        key('y'),
        key('s'),
        key('n'),
        code(KeyCode::Enter),
        key('j'),
        code(KeyCode::Down),
    ] {
        assert_eq!(a.handle_key(k), Action::None, "{k:?}");
        assert_eq!((shown(&a), typed(&a)), (7, None), "{k:?}");
    }
    for k in [code(KeyCode::Right), code(KeyCode::Left), key('h'), key('l')] {
        let mut a = gone();
        a.handle_key(k);
        assert_eq!(shown(&a), 9, "{k:?}");
    }
    let mut a = gone();
    a.handle_key(code(KeyCode::Esc));
    assert!(closed(&a));
    // gone while the reason was typed: nothing is sent
    let mut a = one();
    a.handle_key(key('n'));
    a.handle_key(key('x'));
    a.replace(waiting(vec![]));
    assert_eq!(a.handle_key(code(KeyCode::Enter)), Action::None);
}

#[test]
fn a_long_input_wraps_and_scrolls_and_keeps_every_character() {
    let long = format!("BEGIN{}  two  spaces {}THEEND", "a".repeat(900), "b ".repeat(900));
    for others in [vec![], vec![command(9, "make meadow")]] {
        let mut requests = vec![command(7, &long)];
        requests.extend(others);
        scrolls_through(window(requests));
    }
}

fn scrolls_through(mut a: App) {
    let t = screen(&a);
    assert!(t.contains("BEGIN") && !t.contains("THEEND"), "{t}");
    assert!(t.contains("more lines below"), "{t}");
    assert!(t.contains("two  spaces") || t.contains("two  "), "{t}");
    for down in [key('G'), code(KeyCode::End)] {
        a.handle_key(down);
        assert!(screen(&a).contains("THEEND"), "{}", screen(&a));
        a.handle_key(key('g'));
        assert!(screen(&a).contains("BEGIN"));
    }
    a.handle_key(code(KeyCode::End));
    screen(&a);
    a.handle_key(code(KeyCode::Home));
    assert!(screen(&a).contains("BEGIN"));
    for (down, up) in [
        (key('j'), key('k')),
        (code(KeyCode::Down), code(KeyCode::Up)),
        (code(KeyCode::PageDown), code(KeyCode::PageUp)),
    ] {
        a.handle_key(down);
        assert!(!screen(&a).contains("tool: Bash"), "{down:?}:\n{}", screen(&a));
        a.handle_key(up);
        assert!(screen(&a).contains("tool: Bash"), "{up:?}:\n{}", screen(&a));
    }
    // and while the reason is typed
    a.handle_key(key('n'));
    for (down, up) in [(KeyCode::Down, KeyCode::Up), (KeyCode::PageDown, KeyCode::PageUp)] {
        a.handle_key(code(down));
        assert!(!screen(&a).contains("tool: Bash"), "{down:?}:\n{}", screen(&a));
        a.handle_key(code(up));
        assert!(screen(&a).contains("tool: Bash"), "{up:?}:\n{}", screen(&a));
    }
    assert_eq!((shown(&a), typed(&a)), (7, Some(String::new())));
}

#[test]
fn control_characters_of_the_input_are_written_out_on_screen() {
    let a = window(vec![command(7, "printf '\u{1b}[2J\u{1b}]0;x\u{7}'\nrm\u{202e}")]);
    let t = screen(&a);
    for part in ["‹U+001B›[2J", "‹U+0007›", "⏎", "rm‹U+202E›"] {
        assert!(t.contains(part), "{part}:\n{t}");
    }
    assert!(!t.contains('\u{1b}') && !t.contains('\u{202e}'), "{t:?}");
}

#[test]
fn the_answer_is_written_to_the_store_as_the_owners() {
    let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
    store.init_repo("D:/repo", "asf", "main").unwrap();
    let new = NewIssue {
        title: "Orchard".into(),
        kind: IssueType::Task,
        ..NewIssue::default()
    };
    let issue = store.create_issue(&new).unwrap().id;
    let run = store
        .create_run(&NewRun {
            issue_id: issue.clone(),
            runtime: "fake".into(),
            worktree: ".worktrees/asf-1".into(),
            branch: "feat/asf-1".into(),
            base_sha: "base".into(),
            budget_usd: None,
        })
        .unwrap();
    let ask = |c: &str| {
        let input = serde_json::json!({ "command": c }).to_string();
        store.request_permission(&run.id, "Bash", &input).unwrap().id
    };
    for (answer, words, state) in [
        (PermissionAnswer::Once, "allowed once", PermissionState::Allowed),
        (
            PermissionAnswer::ForRun,
            "allowed for the rest of the run",
            PermissionState::AllowedRun,
        ),
        (
            PermissionAnswer::Deny("use the script".into()),
            "denied",
            PermissionState::Denied,
        ),
    ] {
        let n = ask(words);
        let said = crate::tui::permit(&store, n, &answer).unwrap();
        assert_eq!(said, format!("{issue}: request #{n} {words}"));
        assert_eq!(store.permission(n).unwrap().unwrap().state, state);
        assert!(crate::tui::permit(&store, n, &answer).is_err(), "answered once");
    }
}
