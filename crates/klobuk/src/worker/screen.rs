//! What the pane of a session shows: the input box, errors that end a turn, dialogs.

use super::*;

/// The lines at the bottom of a pane a dialog's key hints stand in, wrapped by a narrow pane or not.
const DIALOG_FOOTER_LINES: usize = 6;

/// The last non-blank lines of the pane as one lower-case line.
fn footer(screen: &str) -> String {
    let lines: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(DIALOG_FOOTER_LINES)..]
        .iter()
        .flat_map(|l| l.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Whether the pane ends in a question dialog: its key hints (`Enter to select ... Esc to cancel`, in
/// either case; a permission prompt has no `to select`) or the review page of several questions.
pub(super) fn shows_question_dialog(screen: &str) -> bool {
    let bottom = footer(screen);
    (bottom.contains("to select") && bottom.contains("to cancel"))
        || (bottom.contains("submit answers") && matches!(dialog_step(screen), DialogStep::Review { .. }))
}

/// How many non-blank lines from the bottom of the pane the error may stand: the input box, its borders
/// and the hint and status lines under it.
pub(super) const API_ERROR_WITHIN: usize = 12;

/// Lines the agent printed start with one of these: the message, a tool call, its result, a spinner.
const AGENT_MARKS: [char; 8] = ['⏺', '●', '⎿', '✻', '✽', '✶', '✳', '✢'];

/// A pane line without its blanks and the box-drawing characters of the input box around it.
fn unframed(line: &str) -> &str {
    line.trim_matches(|c: char| c.is_whitespace() || ('\u{2500}'..='\u{257f}').contains(&c))
}

/// `t` without whitespace and box-drawing characters: text that the input box wrapped compares equal.
pub(super) fn dense(t: &str) -> String {
    t.chars()
        .filter(|c| !c.is_whitespace() && !('\u{2500}'..='\u{257f}').contains(c))
        .collect()
}

// ---- is a typed prompt still in the input box -----------------------------------------------------

/// Where a typed prompt is, as far as the pane text tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Input {
    /// In the input box: not submitted.
    Held,
    /// On the pane, outside the input box.
    Left,
    /// Nowhere on the pane: not drawn yet, scrolled away or covered.
    Unseen,
}

/// An edge of the input box. The top one may carry the session name.
fn is_rule(line: &str) -> bool {
    let line = line.trim();
    line.starts_with(['─', '╭', '╰']) && line.contains("───")
}

/// What stands in Claude Code's input box: the lines between the two lowest rules, when the first of
/// them starts with the prompt mark. `None`: the pane shows no input box.
fn input_box(screen: &str) -> Option<String> {
    let lines: Vec<&str> = screen.lines().collect();
    let bottom = lines.iter().rposition(|l| is_rule(l))?;
    let top = lines[..bottom].iter().rposition(|l| is_rule(l))?;
    let mut inside = lines[top + 1..bottom].iter().map(|l| unframed(l));
    let first = inside.next()?.strip_prefix(['>', '❯'])?;
    Some(std::iter::once(first).chain(inside).collect())
}

/// Where `text`, typed into the pane, is now. The box holds it when it shows the text (wrapped lines
/// compare equal) or the placeholder Claude Code puts there for a long paste. A short text counts only
/// when it is all that stands there, so that it is not found inside other text.
pub(super) fn input_state(screen: &str, text: &str) -> Input {
    let typed = dense(text);
    let probe: String = typed.chars().take(KICKOFF_PROBE_CHARS).collect();
    if let Some(boxed) = input_box(screen).map(|b| dense(&b)) {
        let held = if typed.chars().count() < KICKOFF_PROBE_CHARS {
            boxed == typed
        } else {
            boxed.contains(&probe)
        };
        if held || boxed.starts_with("[Pastedtext#") {
            return Input::Held;
        }
    }
    if dense(screen).contains(&probe) {
        Input::Left
    } else {
        Input::Unseen
    }
}

/// The first three digits of `rest` say a 5xx status (`529 {"type":"overloaded_error"...}`).
fn is_server_error(rest: &str) -> bool {
    let code: String = rest.chars().take_while(char::is_ascii_digit).collect();
    code.len() == 3 && code.starts_with('5')
}

/// An error that sending the turn again can cure: the network (`ENOTFOUND`, unreachable server,
/// timeout), an overloaded or failing server. A rejected request, a bad key or an exhausted quota stay
/// as they are (nothing here would change them).
pub(super) fn transient_api_error(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("API Error:") else {
        return text.starts_with("Request timed out");
    };
    let rest = rest.trim_start();
    let lower = rest.to_lowercase().replace('’', "'");
    const NETWORK: [&str; 10] = [
        "reach the api server",
        "enotfound",
        "econnreset",
        "econnrefused",
        "etimedout",
        "eai_again",
        "timed out",
        "connection error",
        "socket hang up",
        "overloaded",
    ];
    is_server_error(rest) || NETWORK.iter().any(|m| lower.contains(m))
}

/// A pane whose last agent message is a transient API or network error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ApiEnding {
    /// The error line, as printed.
    pub(super) error: String,
    /// What stands in the input box under it: empty when the box is empty.
    pub(super) input: String,
}

/// Looks from the bottom of the pane for the last thing the agent said, when `wanted` knows it: the
/// input box, its borders and the hints under it are skipped, anything the agent printed after it means
/// the turn went on. Returns that line and what stands in the input box under it.
fn pane_ending(screen: &str, wanted: impl Fn(&str) -> bool) -> Option<(&str, String)> {
    let mut input = None;
    for line in screen
        .lines()
        .rev()
        .map(unframed)
        .filter(|l| !l.is_empty())
        .take(API_ERROR_WITHIN)
    {
        let text = line.trim_start_matches(AGENT_MARKS).trim_start();
        if wanted(text) {
            return Some((text, input.unwrap_or_default()));
        }
        if line.starts_with(AGENT_MARKS) {
            return None;
        }
        if input.is_none() {
            input = line.strip_prefix(['>', '❯']).map(|rest| rest.trim().to_string());
        }
    }
    None
}

/// A pane that ends on a transient API or network error. An error that sending again cannot cure is
/// not one.
pub(super) fn api_error_ending(screen: &str) -> Option<ApiEnding> {
    let (text, input) = pane_ending(screen, |t| {
        t.starts_with("API Error:") || t.starts_with("Request timed out")
    })?;
    transient_api_error(text).then(|| ApiEnding {
        error: text.to_string(),
        input,
    })
}

/// A pane whose last agent message says the account's usage limit is reached.
pub(super) struct LimitEnding {
    pub(super) window: WindowKind,
    pub(super) line: String,
    pub(super) input: String,
}

pub(super) fn limit_ending(screen: &str) -> Option<LimitEnding> {
    let (line, input) = pane_ending(screen, |t| limit_window(t).is_some())?;
    Some(LimitEnding {
        window: limit_window(line)?,
        line: line.to_string(),
        input,
    })
}

/// A dialog line without the cursor / box characters in front of its text.
pub(super) fn after_marker(line: &str) -> &str {
    line.trim_start_matches(|c: char| !c.is_alphanumeric())
}

/// The option-1 line of the dialog: the last `1.` line of the screen. The dialog is the newest thing
/// in the pane, so numbered prose or older dialogs above it do not count.
pub(super) fn option_one(lines: &[&str]) -> Option<usize> {
    lines.iter().rposition(|l| after_marker(l).starts_with("1."))
}

/// True when the option-1 line of the dialog carries the selection cursor (`❯` or `>`), i.e. Enter
/// would pick it.
pub(super) fn first_option_has_cursor(screen: &str) -> bool {
    let lines: Vec<&str> = screen.lines().collect();
    option_one(&lines).is_some_and(|i| {
        let l = lines[i];
        l[..l.len() - after_marker(l).len()].contains(['❯', '>'])
    })
}

// ---- dialogs with several questions (AskUserQuestion asked for more than one) ---------------------
//
// Verified live against Claude Code 2.1.325: the dialog shows a tab row `←  ☐ First  ☐ Second  ✔ Submit  →`;
// a digit picks an option AND moves to the next tab by itself (`☒ First`); after the last question the
// pane shows "Review your answers" with `1. Submit answers / 2. Cancel` and Enter submits. So the keys
// are `1`, `2`, `enter`, with no Right between the digits (an extra Right would skip a tab).

/// One question tab of the tab row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tab {
    pub label: String,
    pub answered: bool,
}

/// Where the dialog on a pane stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DialogStep {
    /// No tab row: a one-question dialog, a permission prompt or anything else. One key answers it.
    Single,
    /// A question tab is open: the first unanswered one (`index`), with `answered` tabs done.
    Question {
        tabs: Vec<Tab>,
        index: usize,
        answered: usize,
    },
    /// Every question is answered and the pane asks `Submit answers / Cancel`.
    Review { tabs: Vec<Tab> },
    /// Several questions in the layout of Claude Code 2.1.354: its tab row does not say which are
    /// answered, so klobuk cannot walk them.
    Unmarked,
}

/// The tab row of a multi-question dialog: the question tabs (`☐` open, `☒` answered) followed by the
/// `✔ Submit` tab. A one-question dialog has no such row (its `☐ header` chip has no Submit after it).
pub(super) fn tab_row(screen: &str) -> Option<Vec<Tab>> {
    let is_mark = |c: char| matches!(c, '☐' | '☒' | '☑' | '✔' | '✓');
    screen.lines().rev().find_map(|line| {
        let mut parts: Vec<(char, String)> = Vec::new();
        for c in line.chars() {
            if is_mark(c) {
                parts.push((c, String::new()));
            } else if let Some((_, text)) = parts.last_mut() {
                text.push(c);
            }
        }
        let (mark, tail) = parts.pop()?;
        let submit = tail.trim_matches(|c: char| c.is_whitespace() || c == '←' || c == '→');
        let one_submit = !parts.iter().any(|(m, _)| matches!(m, '✔' | '✓'));
        (matches!(mark, '✔' | '✓') && submit == "Submit" && !parts.is_empty() && one_submit).then(|| {
            parts
                .into_iter()
                .map(|(m, text)| Tab {
                    label: text.trim().to_string(),
                    answered: matches!(m, '☒' | '☑'),
                })
                .collect()
        })
    })
}

/// One numbered option of the dialog on the pane.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Opt {
    pub n: u32,
    pub text: String,
    /// The selection cursor (`❯`) is on it: Enter would pick it.
    pub cursor: bool,
}

fn parse_option(line: &str) -> Option<Opt> {
    let l = line.trim_start();
    let cursor = l.starts_with(['❯', '>']);
    let l = l.trim_start_matches(['❯', '>']).trim_start();
    let digits: String = l.chars().take_while(char::is_ascii_digit).collect();
    let text = l[digits.len()..].strip_prefix(". ")?;
    // a preview box shares the line with the option, a padded gap away
    let boxed = text
        .match_indices(['┌', '│', '└', '├'])
        .find(|(at, _)| text[..*at].ends_with("  "));
    let text = boxed.map_or(text, |(at, _)| &text[..at]);
    Some(Opt {
        n: digits.parse().ok()?,
        text: text.trim().to_string(),
        cursor,
    })
}

/// The options of the newest dialog on the pane: from its last `1.` line down (older dialogs and
/// numbered prose higher up do not count), skipping the description lines in between.
pub(crate) fn options(screen: &str) -> Vec<Opt> {
    let lines: Vec<&str> = screen.lines().collect();
    let Some(first) = lines
        .iter()
        .rposition(|l| parse_option(l).is_some_and(|o| o.n == 1))
    else {
        return Vec::new();
    };
    let mut found: Vec<Opt> = lines[first..].iter().filter_map(|l| parse_option(l)).collect();
    if preview_footer_focused(screen) {
        found.iter_mut().for_each(|o| o.cursor = false);
    }
    found
}

/// Whether the dialog on the pane draws its options beside a preview box. There (Claude Code 2.1.337)
/// a digit only moves the highlight, Enter picks it and `n` opens a notes field. Told by the `Notes:`
/// row right under the box, which stays in the last lines of a pane when the options scroll off it.
pub(crate) fn has_previews(screen: &str) -> bool {
    let lines: Vec<&str> = screen.lines().collect();
    let Some(bottom) = lines.iter().rposition(|l| l.contains('┘')) else {
        return false;
    };
    let below = &lines[bottom + 1..];
    below.iter().take(2).any(|l| l.contains("Notes:"))
        && !below.iter().any(|l| parse_option(l).is_some_and(|o| o.n == 1))
}

/// Down from the last option of a preview dialog moves the pointer to `Chat about this` (which has no
/// number there) while the list keeps its own mark.
pub(crate) fn preview_footer_focused(screen: &str) -> bool {
    has_previews(screen)
        && screen.lines().any(|l| {
            l.trim_start()
                .strip_prefix(['❯', '>'])
                .is_some_and(|rest| rest.trim_start().starts_with("Chat about this"))
        })
}

/// The two options Claude Code adds to every question: they open a text box instead of answering.
pub(crate) fn is_free_text(o: &Opt) -> bool {
    o.text.starts_with("Type something") || o.text.starts_with("Chat about this")
}

/// The option a question's free-text field is: the one just above `Chat about this`. Its text is the
/// placeholder `Type something.` until something is typed, so it cannot be found by that text alone.
pub(super) fn free_text_field(opts: &[Opt]) -> Option<&Opt> {
    let chat = opts.iter().position(|o| o.text.starts_with("Chat about this"))?;
    opts.get(chat.checked_sub(1)?)
}

/// True for the review page's first option (`❯ 1. Submit answers`).
fn is_submit_option(line: &str) -> bool {
    let l = after_marker(line);
    l.starts_with("1.") && l.contains("Submit answers")
}

/// Reads where a multi-question dialog stands from the pane text. Anything without a tab row (or with
/// every tab answered but no review page below it) is [`DialogStep::Single`]: the one-key flow.
pub(crate) fn dialog_step(screen: &str) -> DialogStep {
    let Some(tabs) = tab_row(screen) else {
        return if footer(screen).contains("←/→ to switch") {
            DialogStep::Unmarked
        } else {
            DialogStep::Single
        };
    };
    match tabs.iter().position(|t| !t.answered) {
        Some(index) => {
            let answered = tabs.iter().filter(|t| t.answered).count();
            DialogStep::Question {
                tabs,
                index,
                answered,
            }
        }
        None if screen.lines().any(is_submit_option) => DialogStep::Review { tabs },
        None => DialogStep::Single,
    }
}

/// What the review page lists, one entry per question: `First: Pick A or B? → A`. Only the block under
/// "Review your answers" counts, so a `●` tool line higher up the pane is never read as a question.
pub(crate) fn review_trail(screen: &str) -> Vec<String> {
    let lines: Vec<&str> = screen.lines().collect();
    let Some(head) = lines.iter().rposition(|l| l.contains("Review your answers")) else {
        return Vec::new();
    };
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut question: Option<String> = None;
    for line in &lines[head + 1..] {
        let l = line.trim();
        if let Some(q) = l.strip_prefix('●') {
            question = Some(q.trim().to_string());
        } else if let (Some(a), Some(q)) = (l.strip_prefix('→'), question.take()) {
            pairs.push((q, a.trim().to_string()));
        }
    }
    let labels: Vec<String> = tab_row(screen)
        .map(|tabs| tabs.into_iter().map(|t| t.label).collect())
        .filter(|l: &Vec<String>| l.len() == pairs.len())
        .unwrap_or_default();
    pairs
        .into_iter()
        .enumerate()
        .map(|(i, (q, a))| match labels.get(i) {
            Some(label) => format!("{label}: {q} → {a}"),
            None => format!("{q} → {a}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::tests::*;

    #[test]
    fn the_error_lines_of_an_outage_and_of_a_failing_server_are_transient_a_rejected_request_is_not() {
        for line in [
            "API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)",
            "API Error: Can’t reach the API server",
            "API Error: 529 {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\"}}",
            "API Error: 500 Internal server error",
            "API Error: Request timed out.",
            "API Error: read ECONNRESET",
            "Request timed out",
        ] {
            assert!(transient_api_error(line), "{line}");
        }
        for line in [
            "API Error: 400 {\"error\":{\"message\":\"prompt is too long\"}}",
            "API Error: 401 Invalid API key",
            "API Error: Credit balance is too low",
            "something else",
        ] {
            assert!(!transient_api_error(line), "{line}");
        }
    }

    #[test]
    fn a_pane_that_ends_on_an_api_error_is_recognised_with_its_input_box() {
        let err = "API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)";
        let end = api_error_ending(&pane_after(err, "")).expect("the error is the last message");
        assert_eq!((end.error.as_str(), end.input.as_str()), (err, ""));
        // text in the box is reported, not lost
        assert_eq!(
            api_error_ending(&pane_after(err, "half a thou")).unwrap().input,
            "half a thou"
        );
        // the error without a marker or a frame, as the brief quotes it
        assert!(api_error_ending(&format!("{err}\n")).is_some());
    }

    #[test]
    fn a_turn_that_went_on_after_the_error_or_a_cure_less_error_is_not_an_ending() {
        let err = "API Error: Request timed out.";
        let went_on = format!("{}  ⏺ Bash(cargo test)\n", pane_after(err, ""));
        assert_eq!(
            api_error_ending(&went_on),
            None,
            "the agent printed something after the error"
        );
        assert_eq!(
            api_error_ending(&pane_after("API Error: 401 Invalid API key", "")),
            None
        );
        assert_eq!(api_error_ending("⏺ All done.\n\n╭───╮\n│ >   │\n╰───╯\n"), None);
        assert_eq!(api_error_ending(""), None);
        // an error far above the input box is history
        let old = format!("  ⎿  {err}\n{}", "x line\n".repeat(API_ERROR_WITHIN + 2));
        assert_eq!(api_error_ending(&old), None);
    }

    #[test]
    fn first_option_has_cursor_judges_the_last_option_one_only() {
        let older_marked =
            "> 1. an older list\n  2. x\nSCOPE: a.rs because x\n   1. Grant a.rs\n ❯ 2. Refuse";
        assert!(!first_option_has_cursor(older_marked));
        let newer_marked = "  1. an older list\nSCOPE: a.rs because x\n ❯ 1. Grant a.rs\n   2. Refuse";
        assert!(first_option_has_cursor(newer_marked));
    }

    #[test]
    fn first_option_has_cursor_sees_the_marker_only_on_option_one() {
        assert!(first_option_has_cursor(" ❯ 1. Grant a.rs\n   2. Refuse"));
        assert!(first_option_has_cursor("> 1. Grant a.rs\n  2. Refuse"));
        assert!(!first_option_has_cursor("   1. Grant a.rs\n ❯ 2. Refuse"));
        assert!(!first_option_has_cursor("   1. Grant a.rs\n   2. Refuse"));
        assert!(
            !first_option_has_cursor("a > b\n 11. Grant a.rs"),
            "a > elsewhere is no cursor"
        );
    }

    const PROMPT: &str = "Start asf-1: read .factory/runs/asf-1/brief.md and follow it.";

    #[test]
    fn a_prompt_in_the_input_box_is_held() {
        for screen in [
            pane("● Ready.", &format!("❯ {PROMPT}")),
            // the top rule can carry the session name
            format!("──────────── asf-1-add-greeting ──\n❯\u{a0}{PROMPT}\n{}", "─".repeat(40)),
            // wrapped mid-word inside a drawn box
            "╭──────────────╮\n│ > Start asf-1: read .factory/runs/asf-1/bri │\n│   ef.md and follow it.  │\n╰──────────────╯".to_string(),
        ] {
            assert_eq!(input_state(&screen, PROMPT), Input::Held, "{screen}");
        }
        // Claude Code folds a long paste into a placeholder
        let folded = pane("", "❯ [Pasted text #1 +3 lines]");
        assert_eq!(input_state(&folded, "fix these:\n- a\n- b\n- c"), Input::Held);
        assert_eq!(input_state(&pane("", "❯ yes"), "yes"), Input::Held);
    }

    #[test]
    fn a_prompt_seen_only_outside_the_input_box_has_left() {
        for screen in [
            pane(&format!("❯ {PROMPT}\n\n● Reading the brief."), "❯ "),
            pane(&format!("> {PROMPT}"), "❯ Try \"fix the lint errors\""),
            // no input box at all: a dialog took its place, or the pane is a bare transcript
            format!("> {PROMPT}\nDo you want to proceed?\n ❯ 1. Yes\n   2. No"),
        ] {
            assert_eq!(input_state(&screen, PROMPT), Input::Left, "{screen}");
        }
        // a short reply is not found inside whatever else stands in the box
        let typing = pane("> ok", "❯ look at this first");
        assert_eq!(input_state(&typing, "ok"), Input::Left);
    }

    #[test]
    fn a_prompt_that_is_nowhere_on_the_pane_is_unseen() {
        for screen in [String::new(), pane("● Ready.", "❯ ")] {
            assert_eq!(input_state(&screen, PROMPT), Input::Unseen, "{screen}");
        }
    }

    #[test]
    fn the_tab_row_lists_the_questions_and_marks_the_answered_ones() {
        let tab = |label: &str, answered| Tab {
            label: label.into(),
            answered,
        };
        assert_eq!(
            tab_row(TABS_SECOND),
            Some(vec![tab("First", true), tab("Second", false)])
        );
        // a label with a space, and a row that is not the last line of the capture
        assert_eq!(
            tab_row("x\n← ☐ cli tui  ☒ mod.rs  ✔ Submit →\nPick?"),
            Some(vec![tab("cli tui", false), tab("mod.rs", true)])
        );
        // the header chip of a one-question dialog has no Submit tab
        assert_eq!(tab_row("☐ Scope alias\n\nKeep it?\n❯ 1. Yes\n  2. No"), None);
        assert_eq!(tab_row("✔ Submit"), None, "Submit alone is no tab row");
        assert_eq!(tab_row("no dialog here"), None);
    }

    #[test]
    fn a_dialog_is_a_question_tab_the_review_page_or_a_single_dialog() {
        assert!(matches!(
            dialog_step(TABS_FIRST),
            DialogStep::Question { index: 0, answered: 0, ref tabs } if tabs.len() == 2
        ));
        assert!(matches!(
            dialog_step(TABS_SECOND),
            DialogStep::Question {
                index: 1,
                answered: 1,
                ..
            }
        ));
        assert!(matches!(dialog_step(TABS_REVIEW), DialogStep::Review { .. }));
        for single in [
            "Do you want to proceed?\n ❯ 1. Yes\n   2. No",
            "☐ Scope alias\nKeep it?\n❯ 1. Yes\n  2. No",
            "",
        ] {
            assert_eq!(dialog_step(single), DialogStep::Single, "{single:?}");
        }
        // every tab answered but the review page is not on the screen: the one-key flow
        let answered = TABS_REVIEW.replace("1. Submit answers", "1. Something else");
        assert_eq!(dialog_step(&answered), DialogStep::Single);
    }

    #[test]
    fn a_dialog_with_previews_is_told_apart_and_its_box_stays_out_of_the_options() {
        let preview = "Which one?\n\n❯ 1. Table                      ┌────────┐\n  2. List                       │ 1. row │\n                                └────────┘\n\n                                Notes: press n to add notes\n\n  Chat about this";
        assert!(has_previews(preview));
        let read: Vec<(u32, String, bool)> = options(preview)
            .into_iter()
            .map(|o| (o.n, o.text, o.cursor))
            .collect();
        assert_eq!(read, [(1, "Table".into(), true), (2, "List".into(), false)]);
        // the pointer on the footer: the list keeps its mark, but Enter picks none of it
        let footer = preview.replace("  Chat about this", "❯ Chat about this");
        assert!(preview_footer_focused(&footer) && !preview_footer_focused(preview));
        assert!(options(&footer).iter().all(|o| !o.cursor));
        for plain in [
            "Do you want to proceed?\n ❯ 1. Yes\n   2. No",
            // a table in the worker's prose, with notes under it, is not a dialog with previews
            "└────────┘\nsome text\nmore text\nNotes: see above",
            // an old preview dialog above a newer plain one
            "└────────┘\n\nNotes: press n to add notes\n❯ 1. Yes\n  2. No",
        ] {
            assert!(!has_previews(plain), "{plain:?}");
        }
    }

    #[test]
    fn the_review_trail_pairs_each_question_with_its_answer_and_ignores_tool_lines() {
        let screen = format!("● Bash(ls)\n   → not a question\n{TABS_REVIEW}");
        assert_eq!(
            review_trail(&screen),
            [
                "First: Pick A or B? → A".to_string(),
                "Second: Pick X or Y? → Y".to_string()
            ]
        );
        assert!(review_trail(TABS_FIRST).is_empty());
        assert!(review_trail("● Pick?\n  → A").is_empty(), "no review heading");
    }
}
