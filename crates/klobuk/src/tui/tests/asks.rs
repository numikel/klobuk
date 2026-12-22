//! The window of the questions klobuk holds itself (`[worker] questions = "klobuk"`).

use super::*;
use crate::tui::snapshot::{held_asks, HeldAsk};

fn ask(n: i64, header: &str, question: &str, multi: bool, options: &[(&str, &str)]) -> HeldAsk {
    HeldAsk {
        id: n,
        header: header.into(),
        question: question.into(),
        options: options
            .iter()
            .map(|(l, d)| (l.to_string(), d.to_string()))
            .collect(),
        multi,
    }
}

fn drink() -> HeldAsk {
    ask(
        4,
        "Drink",
        "Which drink?",
        false,
        &[("Tea", "hot leaves"), ("Coffee", "hot beans")],
    )
}

fn size() -> HeldAsk {
    ask(
        5,
        "Size",
        "Which sizes?",
        true,
        &[("Small", "one cup"), ("Large", "two cups")],
    )
}

/// An app on the Agents view whose blocked asf-2 waits for these questions.
fn held_app(asks: Vec<HeldAsk>) -> App {
    let mut s = blocked_snapshot();
    s.held.insert(id("asf-2"), asks);
    let mut a = board_app(s);
    a.handle_key(key('3'));
    a
}

fn answered(pairs: &[(i64, &str)]) -> Action {
    Action::AnswerHeld(
        id("asf-2"),
        pairs.iter().map(|(n, t)| (*n, t.to_string())).collect(),
    )
}

#[test]
fn a_opens_the_question_from_the_store_and_reads_no_pane() {
    let mut a = held_app(vec![drink()]);
    assert_eq!(a.handle_key(key('a')), Action::None);
    let t = render_to_text(&a, 100, 30);
    for part in [
        "Drink",
        "Which drink?",
        "1 Tea",
        "hot leaves",
        "2 Coffee",
        "hot beans",
    ] {
        assert!(t.contains(part), "{part}:\n{t}");
    }
    assert!(!t.contains("worker pane"), "{t}");
    assert_eq!(a.peek_wanted(), None);
}

#[test]
fn a_digit_or_enter_picks_one_option() {
    let mut a = held_app(vec![drink()]);
    a.handle_key(key('a'));
    assert_eq!(a.handle_key(key('2')), answered(&[(4, "Coffee")]));
    assert!(matches!(a.mode(), Mode::Normal), "{:?}", a.mode());

    let mut a = held_app(vec![drink()]);
    a.handle_key(key('a'));
    a.handle_key(code(KeyCode::Down));
    assert_eq!(a.handle_key(code(KeyCode::Enter)), answered(&[(4, "Coffee")]));
}

#[test]
fn several_questions_are_answered_one_after_another_and_handed_over_together() {
    let mut a = held_app(vec![drink(), size()]);
    a.handle_key(key('a'));
    let t = render_to_text(&a, 100, 30);
    assert!(t.contains("question 1 of 2"), "{t}");
    assert_eq!(a.handle_key(key('1')), Action::None);
    let t = render_to_text(&a, 100, 30);
    assert!(t.contains("question 2 of 2") && t.contains("Which sizes?"), "{t}");
    // multiSelect: Space and digits tick, Enter sends the ticked ones
    assert_eq!(
        a.handle_key(code(KeyCode::Enter)),
        Action::None,
        "nothing ticked yet"
    );
    a.handle_key(key(' '));
    a.handle_key(key('2'));
    let t = render_to_text(&a, 100, 30);
    assert!(t.contains("[x] 1 Small") && t.contains("[x] 2 Large"), "{t}");
    assert_eq!(
        a.handle_key(code(KeyCode::Enter)),
        answered(&[(4, "Tea"), (5, "Small, Large")])
    );
}

#[test]
fn a_typed_text_is_an_answer_and_esc_sends_nothing() {
    let mut a = held_app(vec![drink()]);
    a.handle_key(key('a'));
    a.handle_key(key('t'));
    for c in "kompot \"x\" $HOME".chars() {
        a.handle_key(key(c));
    }
    assert!(render_to_text(&a, 100, 30).contains("kompot \"x\" $HOME"));
    assert_eq!(
        a.handle_key(code(KeyCode::Enter)),
        answered(&[(4, "kompot \"x\" $HOME")])
    );

    let mut a = held_app(vec![drink()]);
    a.handle_key(key('a'));
    a.handle_key(key('t'));
    // Esc leaves the text first, the window second
    a.handle_key(code(KeyCode::Esc));
    assert!(!matches!(a.mode(), Mode::Normal));
    assert_eq!(a.handle_key(code(KeyCode::Esc)), Action::None);
    assert!(matches!(a.mode(), Mode::Normal), "{:?}", a.mode());
}

#[test]
fn a_long_question_can_be_read_from_its_start_and_to_its_end() {
    let long = "word ".repeat(200);
    let options: Vec<(String, String)> = (1..=4).map(|n| (format!("Option{n}"), long.clone())).collect();
    let mut q = drink();
    q.question = format!("BEGINNING {long}");
    q.options = options;
    q.options[3].1 = format!("{long} THEEND");
    let mut a = held_app(vec![q]);
    a.handle_key(key('a'));
    // it opens at the start of the question
    let t = render_to_text(&a, 80, 20);
    assert!(t.contains("BEGINNING"), "{t}");
    // Enter does not pick an option nobody has seen
    assert_eq!(a.handle_key(code(KeyCode::Enter)), Action::None);
    let t = render_to_text(&a, 80, 20);
    assert!(t.contains("Option1"), "{t}");
    for _ in 0..3 {
        a.handle_key(code(KeyCode::Down));
    }
    let t = render_to_text(&a, 80, 20);
    assert!(t.contains("Option4"), "{t}");
    let page = |a: &mut App, k: KeyCode| {
        for _ in 0..40 {
            a.handle_key(code(k));
            render_to_text(a, 80, 20);
        }
        render_to_text(a, 80, 20)
    };
    let t = page(&mut a, KeyCode::PageUp);
    assert!(t.contains("BEGINNING") && t.contains("Drink"), "{t}");
    let t = page(&mut a, KeyCode::PageDown);
    assert!(t.contains("THEEND"), "{t}");
    // also while an answer is typed
    a.handle_key(key('t'));
    let t = page(&mut a, KeyCode::PageUp);
    assert!(t.contains("BEGINNING"), "{t}");
}

#[test]
fn held_questions_are_read_from_the_store_and_the_answers_written_to_it() {
    let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
    store.init_repo("D:/repo", "asf", "main").unwrap();
    let new = NewIssue {
        title: "Drinks".into(),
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
    let question = store
        .add_comment(&NewComment {
            issue_id: issue.clone(),
            author: "agent:asf-1".into(),
            kind: CommentType::Question,
            to_lane: "human".into(),
            body: "Which drink?\n- Tea: hot leaves".into(),
            reply_to: None,
        })
        .unwrap()
        .id;
    let ask = serde_json::json!({ "question": "Which drink?", "header": "Drink", "multiSelect": false,
        "options": [{ "label": "Tea", "description": "hot leaves" }] });
    store
        .append_event(&NewEvent {
            kind: klobuk_core::run::DIALOG_ASKED.into(),
            issue_id: Some(issue.clone()),
            run_id: Some(run.id.clone()),
            actor: Some("hook".into()),
            payload: serde_json::json!({ "mode": "klobuk",
                "questions": [{ "id": question, "text": "Which drink?", "ask": ask }] }),
        })
        .unwrap();
    let asks = held_asks(&store, std::slice::from_ref(&run)).unwrap();
    let got = &asks[&issue][0];
    assert_eq!(
        (got.id, got.header.as_str(), got.question.as_str()),
        (question, "Drink", "Which drink?")
    );
    assert_eq!(got.options, [("Tea".to_string(), "hot leaves".to_string())]);
    crate::tui::post_answers(&store, &issue, &[(question, "Tea".into())]).unwrap();
    assert!(held_asks(&store, std::slice::from_ref(&run)).unwrap().is_empty());
    let comments = store.comments(&issue).unwrap();
    let answer = comments.iter().find(|c| c.kind == CommentType::Answer).unwrap();
    assert_eq!((answer.body.as_str(), answer.reply_to), ("Tea", Some(question)));
}

/// The worker waits in the hook (blocked) or gave up and ended its turn (working in the store until the
/// loop looks): from Now and from the Inbox `a` opens the window either way.
#[test]
fn a_in_now_and_in_the_inbox_opens_the_window() {
    for (view, state) in [
        ('1', RunState::Blocked),
        ('4', RunState::Blocked),
        ('4', RunState::Working),
    ] {
        let mut s = snapshot();
        s.runs.retain(|r| r.issue_id == id("asf-2"));
        s.runs[0].state = state;
        s.issues.retain(|i| i.id == id("asf-2"));
        s.blockers.clear();
        s.questions = vec![question(4, "asf-2", "Which drink?", "2026-11-06T11:50:00Z")];
        s.held.insert(id("asf-2"), vec![drink()]);
        s.needs_you = crate::tui::snapshot::compute_needs(&s);
        let mut a = App::new(s);
        a.handle_key(key(view));
        a.handle_key(key('a'));
        assert!(
            matches!(a.mode(), Mode::Questions(_)),
            "view {view}, {state}: {:?}\n{}",
            a.mode(),
            render_to_text(&a, 120, 30)
        );
    }
}

/// The hook gave up and the commit that followed raised a permission prompt: the pane is where that
/// is answered, so `a` shows it, from the run and from the question's own row in Now and Inbox.
#[test]
fn a_shows_the_pane_while_a_held_run_is_blocked_on_a_permission_prompt() {
    let mut s = snapshot();
    s.runs.retain(|r| r.issue_id == id("asf-2"));
    s.runs[0].state = RunState::Blocked;
    s.issues.retain(|i| i.id == id("asf-2"));
    s.blockers.clear();
    s.questions = vec![question(4, "asf-2", "Which drink?", "2026-11-06T11:50:00Z")];
    s.open_dialogs.insert(id("asf-2"), vec![4]);
    s.held.insert(id("asf-2"), vec![drink()]);
    s.needs_you = crate::tui::snapshot::compute_needs(&s);
    let mut prompted = s.clone();
    prompted.runs[0].exit_reason = Some(crate::worker::PERMISSION_PROMPT.into());

    for view in ['1', '3', '4'] {
        let mut a = App::new(prompted.clone());
        a.handle_key(key(view));
        a.handle_key(key('a'));
        assert!(
            matches!(a.mode(), Mode::Answer { .. }),
            "view {view}: {:?}",
            a.mode()
        );
    }
    // a window that was open when the prompt came says so
    let mut a = App::new(s);
    a.handle_key(key('a'));
    assert!(matches!(a.mode(), Mode::Questions(_)), "{:?}", a.mode());
    assert!(!render_to_text(&a, 100, 30).contains("permission prompt"));
    a.replace(prompted);
    let t = render_to_text(&a, 100, 30);
    assert!(t.contains("permission prompt"), "{t}");
}
