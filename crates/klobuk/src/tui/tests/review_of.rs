//! Every view says which issue a reviewer reviews: asf-31 reviews asf-24 in `working_desk`.

use super::*;
use crate::tui::views::board;

/// What a reviewer's row reads, and what follows the id of a review issue.
const TEXT: &str = "asf-24 · opus · round 1";
const LABEL: &str = "asf-31 (review of asf-24)";

/// `working_desk` with the reviewer asking: it then shows in NEEDS YOU, the banner and the Log.
fn asking_reviewer() -> Snapshot {
    let mut s = working_desk();
    s.runs[1].state = RunState::Blocked;
    s.events
        .insert(0, state_event(10, "asf-31", "blocked", "2026-11-06T11:59:30Z"));
    s
}

fn screen(s: Snapshot, view: char, width: u16) -> String {
    let mut a = board_app(s);
    a.handle_key(key(view));
    render_to_text(&a, width, 30)
}

fn line_with(text: &str, needle: &str) -> String {
    text.lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?}:\n{text}"))
        .to_string()
}

#[test]
fn a_reviewer_row_in_now_names_the_reviewed_issue_and_says_review_once() {
    let t = render_to_text(&App::new(working_desk()), 120, 30);
    let row = row_of(&t, "asf-31");
    assert!(row.contains(TEXT), "{row}");
    assert_eq!(row.matches("review").count(), 1, "{row}");
}

#[test]
fn a_narrow_terminal_still_shows_the_reviewed_id() {
    // 80 columns is the smallest screen the TUI draws; the round is what gets cut
    let t = render_to_text(&App::new(working_desk()), 80, 30);
    let row = row_of(&t, "asf-31");
    assert!(row.contains("asf-24") && !row.contains("round 1"), "{row}");
    let t = screen(working_desk(), '3', 80);
    assert!(line_with(&t, "◆ asf-31").contains("asf-24"), "{t}");
}

#[test]
fn the_agents_row_and_the_pane_preview_title_use_the_same_text() {
    let mut a = board_app(working_desk());
    a.handle_key(key('3'));
    a.handle_key(key('j'));
    assert_eq!(a.selected_issue(), Some(id("asf-31")));
    a.set_pane_preview(id("asf-31"), "line".into());
    let t = render_to_text(&a, 140, 30);
    assert!(line_with(&t, "◆ asf-31").contains(TEXT), "{t}");
    assert!(
        line_with(&t, "pane preview").contains(&format!("pane preview · asf-31 · {TEXT} · review-asf-24-")),
        "{t}"
    );
}

/// `working_desk` with its task cancelled: the review is then the only trace of it on the Board.
fn orphaned_review() -> Snapshot {
    let mut s = working_desk();
    s.issues[0].status = Status::Cancelled;
    s
}

#[test]
fn the_board_list_follows_a_review_without_a_task_with_the_reviewed_one_and_the_detail_names_it() {
    let mut a = board_app(orphaned_review());
    let t = render_to_text(&a, 100, 30);
    assert!(line_with(&t, "asf-31").contains(LABEL), "{t}");
    board::select(&mut a.board, &a.snap, &id("asf-31"));
    a.handle_key(code(KeyCode::Enter));
    let t = render_to_text(&a, 120, 30);
    assert!(
        line_with(&t, "Reviews").contains("asf-24 · Strip worker env vars from cli_export tests"),
        "{t}"
    );
}

#[test]
fn a_kanban_card_keeps_the_reviewed_id_when_the_column_is_narrow() {
    let mut a = board_app(orphaned_review());
    a.handle_key(key('b'));
    let wide = render_to_text(&a, 200, 30);
    assert!(wide.contains("(review of asf-24)"), "{wide}");
    // columns of about 13 cells: the note wraps, the id stays whole
    let narrow = render_to_text(&a, 90, 30);
    assert!(
        narrow.contains("(review of") && narrow.contains("asf-24)"),
        "{narrow}"
    );
}

#[test]
fn the_log_names_the_reviewed_issue_after_the_id_of_a_review_issue() {
    let t = screen(asking_reviewer(), '6', 120);
    assert!(line_with(&t, "asf-31 (").contains(LABEL), "{t}");
}

#[test]
fn the_inbox_names_the_reviewed_issue_for_what_needs_you_and_what_informs() {
    let mut s = asking_reviewer();
    s.inbox = vec![comment("asf-31", CommentType::Fyi, "reading the diff")];
    let t = screen(s, '4', 120);
    assert_eq!(t.matches(LABEL).count(), 3, "banner, need and comment:\n{t}");
    assert!(line_with(&t, "reading the diff").contains(LABEL), "{t}");
}

#[test]
fn the_banner_and_the_needs_you_row_of_now_name_the_reviewed_issue() {
    let banner = screen(asking_reviewer(), '2', 120);
    assert!(
        line_with(&banner, "is waiting for your answer").contains(LABEL),
        "{banner}"
    );
    let now = render_to_text(&App::new(asking_reviewer()), 120, 30);
    assert!(now.contains(LABEL), "{now}");
}
