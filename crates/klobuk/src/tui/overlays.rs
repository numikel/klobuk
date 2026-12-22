//! The windows that sit on top of the views: the answer overlay, the help view, the Inbox comment
//! modal, the confirmation and the one-line text input. Each is a [`Mode`] on the app's overlay stack;
//! [`handle_key`] is its pure key handling and [`render`] draws it.
//!
//! Confirmation and text input have no box: their prompt is the footer line, which `chrome.rs` draws.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::time::Duration;

use klobuk_core::*;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;

use super::app::{Action, View, TUI_STOP_REASON};
use super::bindings::{b, footer_hints, Binding, Group, ModeKind, Slot, ANY};
use super::chrome;
use super::snapshot::{text_width, trunc, wrap_text, HeldAsk, Snapshot};
use super::theme::{Mark, Theme};
use crate::worker::{
    dialog_step, has_previews, is_free_text, options, preview_footer_focused, DialogStep, SUBMIT_KEY,
};

/// What the input line is typing for.
#[derive(Debug, Clone, PartialEq)]
pub enum InputTarget {
    Reply(IssueId),
    Config(String),
    /// The new budget in USD of the issue's run.
    Budget(IssueId),
    /// An answer to QUESTION comment `.1` on the issue.
    Answer(IssueId, i64),
    /// Why the loop is stopped.
    StopReason,
}

/// How far PgUp and PgDn scroll the window of a held question.
const PAGE_LINES: usize = 5;

/// The window of the questions klobuk holds for a worker: one question at a time, the answers handed
/// over together. It keeps its own copy of the questions, so a refresh cannot move them under a key.
#[derive(Debug, Clone, PartialEq)]
pub struct Asking {
    pub id: IssueId,
    asks: Vec<HeldAsk>,
    /// The answers given so far; the next one is of `asks[answers.len()]`.
    answers: Vec<String>,
    cursor: usize,
    ticked: BTreeSet<usize>,
    /// The free text while it is typed.
    text: Option<String>,
    /// Scroll with the highlighted option; `false` leaves the window where the owner put it, which is
    /// the start of a question that has just opened.
    follow: bool,
    /// The first line shown: what the owner scrolls, kept within the text by the drawing.
    top: Cell<usize>,
    /// Written by the drawing: the highlighted option starts outside the window.
    unseen: Cell<bool>,
}

impl Asking {
    /// `asks` is never empty (see `held_asks`).
    pub fn new(id: IssueId, asks: Vec<HeldAsk>) -> Asking {
        Asking {
            id,
            asks,
            answers: Vec::new(),
            cursor: 0,
            ticked: BTreeSet::new(),
            text: None,
            follow: false,
            top: Cell::new(0),
            unseen: Cell::new(false),
        }
    }

    fn current(&self) -> &HeldAsk {
        &self.asks[self.answers.len()]
    }

    /// Takes `answer` for the current question; after the last one all of them go out.
    fn take(mut self, answer: String) -> (Option<Mode>, Action) {
        self.answers.push(answer);
        if self.answers.len() < self.asks.len() {
            self.cursor = 0;
            self.ticked.clear();
            self.text = None;
            self.follow = false;
            self.top.set(0);
            self.unseen.set(false);
            return (Some(Mode::Questions(self)), Action::None);
        }
        let answers = self.asks.iter().map(|a| a.id).zip(self.answers).collect();
        (None, Action::AnswerHeld(self.id, answers))
    }

    fn key(mut self, key: KeyEvent) -> (Option<Mode>, Action) {
        let page = match key.code {
            KeyCode::PageUp => Some(self.top.get().saturating_sub(PAGE_LINES)),
            KeyCode::PageDown => Some(self.top.get() + PAGE_LINES),
            _ => None,
        };
        if let Some(top) = page {
            self.follow = false;
            self.top.set(top);
            return (Some(Mode::Questions(self)), Action::None);
        }
        if let Some(mut buf) = self.text.take() {
            return match key.code {
                KeyCode::Esc => (Some(Mode::Questions(self)), Action::None),
                KeyCode::Enter if !buf.trim().is_empty() => {
                    let answer = buf.trim().to_string();
                    self.take(answer)
                }
                _ => {
                    edit_line(&mut buf, &key);
                    self.text = Some(buf);
                    (Some(Mode::Questions(self)), Action::None)
                }
            };
        }
        if is_chord(&key) {
            return (Some(Mode::Questions(self)), Action::None);
        }
        let ask = self.current().clone();
        let (multi, count) = (ask.multi, ask.options.len());
        let mut chosen = None;
        // Enter and Space act on the highlight: show it first when it was scrolled out of sight
        if self.unseen.get() && matches!(key.code, KeyCode::Enter | KeyCode::Char(' ')) {
            self.follow = true;
            self.unseen.set(false);
            return (Some(Mode::Questions(self)), Action::None);
        }
        if matches!(
            key.code,
            KeyCode::Up | KeyCode::Down | KeyCode::Char('j' | 'k' | ' ' | '1'..='9')
        ) {
            self.follow = true;
        }
        match key.code {
            KeyCode::Esc => return (None, Action::None),
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.cursor = (self.cursor + 1).min(count.saturating_sub(1));
            }
            KeyCode::Char('t') => self.text = Some(String::new()),
            KeyCode::Char(c @ '1'..='9') => {
                let n = c as usize - '1' as usize;
                if n < count {
                    self.cursor = n;
                    if !multi {
                        chosen = Some(ask.options[n].0.clone());
                    } else if !self.ticked.remove(&n) {
                        self.ticked.insert(n);
                    }
                }
            }
            KeyCode::Char(' ') if multi && self.cursor < count => {
                if !self.ticked.remove(&self.cursor) {
                    self.ticked.insert(self.cursor);
                }
            }
            KeyCode::Enter if multi => {
                if !self.ticked.is_empty() {
                    // the form Claude Code itself hands a multiSelect answer over in
                    let labels: Vec<&str> = self.ticked.iter().map(|&n| ask.options[n].0.as_str()).collect();
                    chosen = Some(labels.join(", "));
                }
            }
            KeyCode::Enter => chosen = ask.options.get(self.cursor).map(|o| o.0.clone()),
            _ => {}
        }
        match chosen {
            Some(answer) => self.take(answer),
            None => (Some(Mode::Questions(self)), Action::None),
        }
    }
}

/// One window on the overlay stack.
#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    /// No window: the keyboard talks to the views. Never stored on the stack.
    Normal,
    Input {
        prompt: String,
        buf: String,
        target: InputTarget,
    },
    /// One permission request in full, scrolled `scroll` lines down; `reason` is `Some` while the
    /// sentence of a denial is typed.
    Permission {
        request: i64,
        scroll: u16,
        reason: Option<String>,
    },
    /// The questions klobuk holds itself: no pane is involved.
    Questions(Asking),
    Confirm {
        what: String,
        action: Box<Action>,
    },
    /// The answer overlay for a blocked run. `text` is `Some` while a free-text reply is typed.
    Answer {
        id: IssueId,
        /// Last lines of the worker pane (empty until the peek arrives).
        screen: String,
        text: Option<String>,
        /// Where the overlay is in a dialog with several questions.
        walk: Walk,
    },
    /// The Inbox modal with one comment in full, scrolled `scroll` lines down.
    Comment {
        comment: Comment,
        scroll: u16,
    },
    /// The key reference page.
    Help {
        scroll: u16,
    },
    /// The live output of the gate in flight, read from the snapshot on every frame, so it moves while
    /// the window is open. `asked` is the issue it was opened from; `back` is how many lines it is
    /// scrolled up from the newest one (0 follows the tail).
    Gate {
        asked: IssueId,
        back: u16,
    },
}

/// How long the overlay waits for the pane to move on after a key before it takes keys again.
pub const WAIT_TTL: Duration = Duration::from_secs(3);

/// How many times the pane is read again after Up or Down (about a second of the event loop).
const MOVE_LOOKS: u8 = 5;

/// What the answer overlay remembers while it walks through a dialog with several questions (tabs).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Walk {
    /// Key mode (`k`): every key goes straight to the pane and the overlay stays open.
    pub raw: bool,
    /// What the human picked so far, one entry per answered tab (`First: 1 A`).
    pub picked: Vec<String>,
    /// Set while a key just went out: the pane has to show the next step before the overlay takes another.
    pub wait: Option<Wait>,
}

/// A key is on its way: the pane text before it, and how far the dialog has to get.
#[derive(Debug, Clone, PartialEq)]
pub struct Wait {
    before: String,
    /// Tabs that have to read as answered (the same count as before for a key that stays on the tab).
    answered: usize,
    /// Reads left of the follow after Up or Down; 0 for a wait that holds keys back until the pane
    /// moves on.
    looks: u8,
    /// When the overlay first saw the wait (the app stamps it in `advance`), for the [`WAIT_TTL`].
    pub since: Option<Duration>,
}

impl Wait {
    fn new(screen: &str, answered: usize) -> Wait {
        Wait {
            before: screen.to_string(),
            answered,
            looks: 0,
            since: None,
        }
    }

    /// After Up or Down: read the pane a few times so the moved highlight shows. Whether the pane
    /// ignored the key (first or last option) cannot be told, so nothing waits for a change.
    fn follow() -> Wait {
        Wait {
            looks: MOVE_LOOKS,
            ..Wait::new("", 0)
        }
    }

    fn holds_keys(&self) -> bool {
        self.looks == 0
    }
}

/// Stores a freshly read pane. A wait that holds keys ends when the pane shows what it was for: the
/// text changed and, in a tabbed dialog, as many tabs are answered as the key should have answered.
/// A follow ends after its reads.
pub fn take_screen(screen: &mut String, walk: &mut Walk, text: String) {
    if let Some(w) = &mut walk.wait {
        let done = if w.holds_keys() {
            text != w.before
                && match dialog_step(&text) {
                    DialogStep::Question { answered, .. } => answered >= w.answered,
                    DialogStep::Review { .. } | DialogStep::Single | DialogStep::Unmarked => true,
                }
        } else {
            w.looks -= 1;
            w.looks == 0
        };
        if done {
            walk.wait = None;
        }
    }
    *screen = text;
}

impl Mode {
    pub fn kind(&self) -> ModeKind {
        match self {
            Mode::Normal => ModeKind::Normal,
            Mode::Input { .. } => ModeKind::Input,
            Mode::Confirm { .. } => ModeKind::Confirm,
            Mode::Permission { reason: None, .. } => ModeKind::Permission,
            Mode::Permission { .. } => ModeKind::PermissionReason,
            Mode::Answer { text: None, .. } => ModeKind::Answer,
            Mode::Answer { text: Some(_), .. } => ModeKind::AnswerText,
            Mode::Questions(a) if a.text.is_none() => ModeKind::Questions,
            Mode::Questions(_) => ModeKind::QuestionsText,
            Mode::Comment { .. } => ModeKind::Comment,
            Mode::Help { .. } => ModeKind::Help,
            Mode::Gate { .. } => ModeKind::Gate,
        }
    }
}

use ModeKind as M;

/// The keys of the windows themselves (typing and the question are in the global table).
pub const BINDINGS: &[Binding] = &[
    // ---- Help page ----
    // The page's own hint row is "j/k scroll   Esc close   ? close" (the mockup), so the two closing
    // keys are two hints.
    b(
        "j/k",
        "scroll",
        "scroll the key reference",
        Group::Window,
        ANY,
        &[M::Help],
        Slot::Hint,
    ),
    b(
        "Esc",
        "close",
        "close the key reference",
        Group::Window,
        ANY,
        &[M::Help],
        Slot::Hint,
    ),
    b(
        "?",
        "close",
        "close the key reference",
        Group::Window,
        ANY,
        &[M::Help],
        Slot::Hint,
    ),
    b(
        "PageUp / PageDown",
        "page",
        "scroll the key reference by ten lines",
        Group::Window,
        ANY,
        &[M::Help],
        Slot::None,
    ),
    b(
        "g / Home",
        "top",
        "jump to the top of the key reference",
        Group::Window,
        ANY,
        &[M::Help],
        Slot::None,
    ),
    b(
        "G / End",
        "bottom",
        "jump to the bottom of the key reference",
        Group::Window,
        ANY,
        &[M::Help],
        Slot::None,
    ),
    // ---- Gate output ----
    b(
        "j / k",
        "scroll",
        "scroll the live gate output; it follows the newest line until you scroll up",
        Group::Window,
        ANY,
        &[M::Gate],
        Slot::Hint,
    ),
    b(
        "G",
        "follow",
        "jump to the newest line and follow the output again",
        Group::Window,
        ANY,
        &[M::Gate],
        Slot::Hint,
    ),
    b(
        "Esc",
        "close",
        "close the live gate output",
        Group::Window,
        ANY,
        &[M::Gate],
        Slot::Hint,
    ),
    // ---- Inbox comment ----
    b(
        "j / k",
        "scroll",
        "scroll the open comment",
        Group::Window,
        ANY,
        &[M::Comment],
        Slot::Hint,
    ),
    b(
        "Esc",
        "close",
        "close the open comment (nothing is marked read)",
        Group::Window,
        ANY,
        &[M::Comment],
        Slot::Hint,
    ),
    b(
        "PageUp / PageDown",
        "page",
        "scroll the open comment by ten lines",
        Group::Window,
        ANY,
        &[M::Comment],
        Slot::None,
    ),
    b(
        "g / Home",
        "top",
        "jump to the top of the open comment",
        Group::Window,
        ANY,
        &[M::Comment],
        Slot::None,
    ),
    b(
        "G / End",
        "bottom",
        "jump to the bottom of the open comment",
        Group::Window,
        ANY,
        &[M::Comment],
        Slot::None,
    ),
    // ---- Answer overlay ----
    b(
        "Up / Down",
        "move",
        "move the highlight in the worker's pane; the window stays open",
        Group::Window,
        ANY,
        &[M::Answer],
        Slot::Hint,
    ),
    b(
        "1 - 9",
        "answer",
        "answer with that option (options with previews: use Up/Down and Enter)",
        Group::Window,
        ANY,
        &[M::Answer],
        Slot::Hint,
    ),
    b(
        "Enter",
        "answer",
        "answer with the highlighted option",
        Group::Window,
        ANY,
        &[M::Answer],
        Slot::Hint,
    ),
    b(
        "y / n",
        "answer",
        "send y or n to the worker",
        Group::Window,
        ANY,
        &[M::Answer],
        Slot::Hint,
    ),
    b(
        "t",
        "type",
        "type a free-text reply instead",
        Group::Window,
        ANY,
        &[M::Answer],
        Slot::Hint,
    ),
    b(
        "k",
        "key mode",
        "send every key straight to the pane, Left/Right/Tab too, and stay open (k again leaves it); a dialog with several questions is otherwise answered tab by tab and submitted by klobuk",
        Group::Window,
        ANY,
        &[M::Answer],
        Slot::None,
    ),
    b(
        "Esc",
        "close",
        "close the overlay without sending anything",
        Group::Window,
        ANY,
        &[M::Answer],
        Slot::Hint,
    ),
    b(
        "Enter",
        "send",
        "send the typed reply",
        Group::Window,
        ANY,
        &[M::AnswerText],
        Slot::Hint,
    ),
    b(
        "Esc",
        "close",
        "close the overlay without sending",
        Group::Window,
        ANY,
        &[M::AnswerText],
        Slot::Hint,
    ),
    // ---- Permission request ----
    b(
        "y",
        "once",
        "allow this call once",
        Group::Window,
        ANY,
        &[M::Permission],
        Slot::Hint,
    ),
    b(
        "s",
        "this run",
        "allow this exact tool and input for the rest of the run",
        Group::Window,
        ANY,
        &[M::Permission],
        Slot::Hint,
    ),
    b(
        "n",
        "deny",
        "deny, with a reason the worker receives",
        Group::Window,
        ANY,
        &[M::Permission],
        Slot::Hint,
    ),
    b(
        "Left / Right",
        "switch",
        "show the previous or next pending request (h / l work too)",
        Group::Window,
        ANY,
        &[M::Permission],
        Slot::Hint,
    ),
    b(
        "j / k",
        "scroll",
        "scroll a long input (arrows, PageUp / PageDown, g / G work too)",
        Group::Window,
        ANY,
        &[M::Permission],
        Slot::Hint,
    ),
    b(
        "Esc",
        "close",
        "close without answering",
        Group::Window,
        ANY,
        &[M::Permission],
        Slot::Hint,
    ),
    b(
        "Enter",
        "deny",
        "deny with the typed reason",
        Group::Window,
        ANY,
        &[M::PermissionReason],
        Slot::Hint,
    ),
    b(
        "Esc",
        "back",
        "go back to the request",
        Group::Window,
        ANY,
        &[M::PermissionReason],
        Slot::Hint,
    ),
    // ---- Questions klobuk holds ----
    b(
        "j / k",
        "move",
        "move the highlight (arrows work too)",
        Group::Window,
        ANY,
        &[M::Questions],
        Slot::Hint,
    ),
    b(
        "1 - 9",
        "pick",
        "pick that option (several allowed: tick it)",
        Group::Window,
        ANY,
        &[M::Questions],
        Slot::Hint,
    ),
    b(
        "Space",
        "tick",
        "tick the highlighted option, where several are allowed",
        Group::Window,
        ANY,
        &[M::Questions],
        Slot::Hint,
    ),
    b(
        "Enter",
        "answer",
        "answer with the highlighted or the ticked options",
        Group::Window,
        ANY,
        &[M::Questions],
        Slot::Hint,
    ),
    b(
        "t",
        "type",
        "type an answer of your own",
        Group::Window,
        ANY,
        &[M::Questions],
        Slot::Hint,
    ),
    b(
        "PgUp/PgDn",
        "scroll",
        "scroll a long question",
        Group::Window,
        ANY,
        &[M::Questions],
        Slot::Hint,
    ),
    b(
        "Esc",
        "close",
        "close without sending anything",
        Group::Window,
        ANY,
        &[M::Questions],
        Slot::Hint,
    ),
    b(
        "Enter",
        "answer",
        "answer with the typed text",
        Group::Window,
        ANY,
        &[M::QuestionsText],
        Slot::Hint,
    ),
    b(
        "PgUp/PgDn",
        "scroll",
        "scroll a long question",
        Group::Window,
        ANY,
        &[M::QuestionsText],
        Slot::Hint,
    ),
    b(
        "Esc",
        "back",
        "go back to the options",
        Group::Window,
        ANY,
        &[M::QuestionsText],
        Slot::Hint,
    ),
];

// ---------------------------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------------------------

/// Ctrl+C (and only that, not the AltGr Ctrl+Alt+C of a Polish layout).
pub fn is_ctrl_c(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
        && matches!(key.code, KeyCode::Char('c' | 'C'))
}

/// A Ctrl or Alt chord: never text, never a plain binding.
pub fn is_chord(key: &KeyEvent) -> bool {
    key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Deletes the last word and the blanks after it, like readline's Ctrl+W.
fn delete_word(buf: &mut String) {
    while buf.ends_with(char::is_whitespace) {
        buf.pop();
    }
    while buf.chars().last().is_some_and(|c| !c.is_whitespace()) {
        buf.pop();
    }
}

/// Applies one key to a single-line text buffer. Ctrl+U clears, Ctrl+W deletes a word, and a
/// Ctrl or Alt chord never inserts its character. The one exception is Ctrl+Alt together: Windows
/// reports AltGr (Polish ą ę ł ó ...) that way, and that is text.
pub fn edit_line(buf: &mut String, key: &KeyEvent) {
    let m = key.modifiers;
    let (ctrl, alt) = (m.contains(KeyModifiers::CONTROL), m.contains(KeyModifiers::ALT));
    match key.code {
        KeyCode::Backspace => {
            buf.pop();
        }
        KeyCode::Char('u') if ctrl && !alt => buf.clear(),
        KeyCode::Char('w') if ctrl && !alt => delete_word(buf),
        KeyCode::Char(c) if (!ctrl && !alt) || (ctrl && alt) => buf.push(c),
        _ => {}
    }
}

/// New scroll offset after `key` in a scrollable window, or `None` when the key does not scroll.
fn scrolled(key: &KeyEvent, scroll: u16, max: u16) -> Option<u16> {
    if is_chord(key) {
        return None;
    }
    Some(match key.code {
        KeyCode::Char('j') | KeyCode::Down => scroll.saturating_add(1).min(max),
        KeyCode::Char('k') | KeyCode::Up => scroll.saturating_sub(1),
        KeyCode::PageDown => scroll.saturating_add(10).min(max),
        KeyCode::PageUp => scroll.saturating_sub(10),
        KeyCode::Char('g') | KeyCode::Home => 0,
        KeyCode::Char('G') | KeyCode::End => max,
        _ => return None,
    })
}

/// Handles `key` for the open window `mode` and returns the window that stays open (`None` = closed)
/// with the action the key asked for. `scroll_max` is the largest useful scroll the renderer reported.
/// Ctrl+C is the app's business and never gets here.
pub fn handle_key(mode: Mode, key: KeyEvent, scroll_max: u16) -> (Option<Mode>, Action) {
    match mode {
        Mode::Normal => (None, Action::None),
        // see `permission_key`, which the app calls
        mode @ Mode::Permission { .. } => (Some(mode), Action::None),
        Mode::Input {
            prompt,
            mut buf,
            target,
        } => match key.code {
            KeyCode::Esc => (None, Action::None),
            KeyCode::Enter => {
                // a stop always carries a reason: an empty line is the offered one
                if target == InputTarget::StopReason {
                    let typed = buf.trim();
                    let reason = if typed.is_empty() { TUI_STOP_REASON } else { typed };
                    return (None, Action::StopLoop(reason.to_string()));
                }
                if buf.trim().is_empty() {
                    return (None, Action::None);
                }
                let text = buf.trim().to_string();
                let action = match target {
                    InputTarget::Reply(id) => Action::Reply(id, text),
                    InputTarget::Config(key) => Action::SetConfig(key, text),
                    InputTarget::Budget(id) => Action::RaiseBudget(id, text),
                    InputTarget::Answer(id, question) => Action::Answer(id, question, text),
                    InputTarget::StopReason => Action::StopLoop(text),
                };
                (None, action)
            }
            _ => {
                edit_line(&mut buf, &key);
                (Some(Mode::Input { prompt, buf, target }), Action::None)
            }
        },
        Mode::Confirm { action, .. } => match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') if !is_chord(&key) => (None, *action),
            _ => (None, Action::None),
        },
        Mode::Answer {
            id,
            screen,
            text,
            walk,
        } => handle_answer_key(key, id, screen, text, walk),
        Mode::Questions(asking) => asking.key(key),
        Mode::Comment { comment, scroll } => {
            if key.code == KeyCode::Esc && !is_chord(&key) {
                (None, Action::None)
            } else {
                let scroll = scrolled(&key, scroll, scroll_max).unwrap_or(scroll);
                (Some(Mode::Comment { comment, scroll }), Action::None)
            }
        }
        Mode::Gate { asked, back } => {
            let closes = matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) && !is_chord(&key);
            if closes {
                return (None, Action::None);
            }
            // scrolled from the newest line: down is towards it, up is away from it
            let back = match key.code {
                _ if is_chord(&key) => back,
                KeyCode::Char('j') | KeyCode::Down => back.saturating_sub(1),
                KeyCode::Char('k') | KeyCode::Up => back.saturating_add(1).min(scroll_max),
                KeyCode::PageDown => back.saturating_sub(10),
                KeyCode::PageUp => back.saturating_add(10).min(scroll_max),
                KeyCode::Char('g') | KeyCode::Home => scroll_max,
                KeyCode::Char('G') | KeyCode::End => 0,
                _ => back,
            };
            (Some(Mode::Gate { asked, back }), Action::None)
        }
        Mode::Help { scroll } => {
            let closes = matches!(key.code, KeyCode::Esc | KeyCode::Char('?' | 'q')) && !is_chord(&key);
            if closes {
                (None, Action::None)
            } else {
                let scroll = scrolled(&key, scroll, scroll_max).unwrap_or(scroll);
                (Some(Mode::Help { scroll }), Action::None)
            }
        }
    }
}

/// The key name Herdr's `send-keys` takes for `code`, for the keys the overlay forwards as they are.
fn key_name(code: KeyCode, raw: bool) -> Option<String> {
    match code {
        KeyCode::Char(c @ ('1'..='9' | 'y' | 'n')) => Some(c.to_string()),
        KeyCode::Enter => Some("enter".into()),
        KeyCode::Up => Some("up".into()),
        KeyCode::Down => Some("down".into()),
        // Moving between tabs by hand is what key mode is for; the one-key flow never needed it.
        KeyCode::Left if raw => Some("left".into()),
        KeyCode::Right if raw => Some("right".into()),
        KeyCode::Tab if raw => Some("tab".into()),
        _ => None,
    }
}

/// Keys inside the answer overlay: nothing else is bound while it is open.
///
/// Up and Down only move: the key goes to the pane, the overlay stays open and reads the pane again.
///
/// A dialog with one question (or none the overlay knows), and the review page: digits, Enter, `y` and
/// `n` go to the worker pane as keys and close the overlay. A dialog with several questions (a tab row
/// `☐ First  ☐ Second  ✔ Submit`) is walked one question at a time: a digit (or Enter on the
/// highlighted option) answers the open tab and the overlay waits for the pane to show the next one;
/// the answer to the last tab also sends the Submit step ([`SUBMIT_KEY`]) and closes. Where the
/// options have previews only Enter answers, so digits, `y` and `n` are not sent. `k` switches to key
/// mode (every key goes to the pane, Left/Right/Tab too, the overlay stays open), `t` types a reply,
/// Esc closes without sending.
fn handle_answer_key(
    key: KeyEvent,
    id: IssueId,
    screen: String,
    text: Option<String>,
    mut walk: Walk,
) -> (Option<Mode>, Action) {
    if let Some(mut buf) = text {
        return match key.code {
            KeyCode::Esc => (None, Action::None),
            KeyCode::Enter if !buf.trim().is_empty() => {
                let reply = buf.trim().to_string();
                match dialog_step(&screen) {
                    // A typed answer on a question tab that is not the last: the worker types it into the
                    // tab's free-text option and the walk goes on with the next question. On the last tab
                    // the worker also submits, so the overlay closes like it does for a digit.
                    DialogStep::Question {
                        tabs,
                        index,
                        answered,
                    } if answered + 1 != tabs.len() => {
                        let label = tabs.get(index).map_or("", |t| t.label.as_str());
                        walk.picked.push(format!("{label}: typed {reply}"));
                        walk.wait = Some(Wait::new(&screen, answered + 1));
                        let mode = Mode::Answer {
                            id: id.clone(),
                            screen,
                            text: None,
                            walk,
                        };
                        (Some(mode), Action::Reply(id, reply))
                    }
                    _ => (None, Action::Reply(id, reply)),
                }
            }
            _ => {
                edit_line(&mut buf, &key);
                let text = Some(buf);
                (
                    Some(Mode::Answer {
                        id,
                        screen,
                        text,
                        walk,
                    }),
                    Action::None,
                )
            }
        };
    }
    let keep = |id, screen, walk| {
        (
            Some(Mode::Answer {
                id,
                screen,
                text: None,
                walk,
            }),
            Action::None,
        )
    };
    // The overlay stays open while the keys go out.
    let stay_and_send = |id: IssueId, screen, walk, keys| {
        let (mode, _) = keep(id.clone(), screen, walk);
        (mode, Action::Keys(id, keys))
    };
    match key.code {
        // A chord is never an answer: Ctrl+3 must not send "3" to the worker.
        _ if is_chord(&key) => return keep(id, screen, walk),
        KeyCode::Esc => return (None, Action::None),
        // a typed reply cannot be aimed at one of the unmarked questions
        KeyCode::Char('t') if dialog_step(&screen) == DialogStep::Unmarked => return keep(id, screen, walk),
        KeyCode::Char('t') => {
            let mode = Mode::Answer {
                id,
                screen,
                text: Some(String::new()),
                walk,
            };
            return (Some(mode), Action::None);
        }
        KeyCode::Char('k') => {
            walk.raw = !walk.raw;
            // A key sent in key mode may have left the pane as it was: do not make the next step wait for it.
            walk.wait = None;
            return keep(id, screen, walk);
        }
        _ => {}
    }
    let Some(name) = key_name(key.code, walk.raw) else {
        return keep(id, screen, walk);
    };
    let moves = matches!(key.code, KeyCode::Up | KeyCode::Down);
    if walk.raw {
        // Key mode: the key goes out and the overlay stays, re-reading the pane to show what it did.
        walk.wait = Some(if moves {
            Wait::follow()
        } else {
            Wait::new(&screen, 0)
        });
        return stay_and_send(id, screen, walk, vec![name]);
    }
    let step = dialog_step(&screen);
    if matches!(step, DialogStep::Question { .. }) && walk.wait.as_ref().is_some_and(Wait::holds_keys) {
        // The pane is still moving: a key now would land on the tab that is going away.
        return keep(id, screen, walk);
    }
    if moves {
        walk.wait = Some(Wait::follow());
        return stay_and_send(id, screen, walk, vec![name]);
    }
    // Beside a preview a digit only moves the highlight and `n` opens the notes: neither answers.
    if has_previews(&screen) && key.code != KeyCode::Enter {
        return keep(id, screen, walk);
    }
    match step {
        DialogStep::Question {
            tabs,
            index,
            answered,
        } => {
            let opts = options(&screen);
            let found = match name.as_str() {
                "enter" => opts.iter().find(|o| o.cursor),
                digits => digits
                    .parse::<u32>()
                    .ok()
                    .and_then(|n| opts.iter().find(|o| o.n == n)),
            };
            // An option that opens a text box (or the unnumbered `Chat about this` under previews):
            // only the key goes out and the tab stays open; the next peek shows what the pane did.
            let opens_text =
                found.is_some_and(is_free_text) || (name == "enter" && preview_footer_focused(&screen));
            match found {
                _ if opens_text => {
                    walk.wait = Some(Wait::new(&screen, answered));
                    stay_and_send(id, screen, walk, vec![name])
                }
                // A digit beyond the options, y/n, Enter with no cursor on the pane: nothing to answer.
                None => keep(id, screen, walk),
                Some(o) => {
                    let label = tabs.get(index).map_or("", |t| t.label.as_str());
                    walk.picked.push(format!("{label}: {} {}", o.n, o.text));
                    walk.wait = Some(Wait::new(&screen, answered + 1));
                    if answered + 1 == tabs.len() {
                        // The last question: the Submit step goes with it, and the dialog is done.
                        (None, Action::Keys(id, vec![name, SUBMIT_KEY.to_string()]))
                    } else {
                        stay_and_send(id, screen, walk, vec![name])
                    }
                }
            }
        }
        // which question a key would answer is unknown: nothing is sent
        DialogStep::Unmarked => keep(id, screen, walk),
        // One question, the review page, or a screen the overlay does not know: the one-key flow.
        DialogStep::Single | DialogStep::Review { .. } => (None, Action::Keys(id, vec![name])),
    }
}

// ---------------------------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------------------------

/// Offset of the first visible line, clamped to the scrollable range; publishes the range so that
/// `j` stops at the end.
fn clamp_scroll(scroll_max: &Cell<u16>, total: usize, visible: usize, scroll: u16) -> usize {
    let max = total.saturating_sub(visible).min(u16::MAX as usize);
    scroll_max.set(max as u16);
    (scroll as usize).min(max)
}

/// What the windows are drawn against.
pub struct Screen<'a> {
    /// The whole frame: the help page covers it and draws its own title and hints.
    pub area: Rect,
    /// The rows between the banner and the rule: boxed windows are centred in it, so the chrome stays
    /// visible around them.
    pub body: Rect,
    pub view: View,
    pub snap: &'a Snapshot,
    pub theme: &'a Theme,
    /// Written by the windows that scroll: the largest useful scroll.
    pub scroll_max: &'a Cell<u16>,
}

/// The keys of the permission window; `pending` is what waits now. A request that stopped waiting
/// takes no answer, and only Left or Right moves to another one.
pub fn permission_key(
    mode: Mode,
    key: KeyEvent,
    scroll_max: u16,
    pending: &[Permission],
) -> (Option<Mode>, Action) {
    let Mode::Permission {
        request,
        mut scroll,
        mut reason,
    } = mode
    else {
        return (Some(mode), Action::None);
    };
    let keep = |request, scroll, reason| {
        let mode = Mode::Permission {
            request,
            scroll,
            reason,
        };
        (Some(mode), Action::None)
    };
    if is_chord(&key) {
        return keep(request, scroll, reason);
    }
    let waits = pending.iter().any(|p| p.id == request);
    if let Some(text) = &mut reason {
        match key.code {
            KeyCode::Esc => reason = None,
            KeyCode::Enter => {
                let why = text.trim().to_string();
                if waits && !why.is_empty() {
                    return (None, Action::Permit(request, PermissionAnswer::Deny(why)));
                }
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                scroll = scrolled(&key, scroll, scroll_max).unwrap_or(scroll);
            }
            _ => {
                edit_line(text, &key);
            }
        }
        return keep(request, scroll, reason);
    }
    let answer = |a| (None, Action::Permit(request, a));
    match key.code {
        KeyCode::Esc => (None, Action::None),
        KeyCode::Char('y') if waits => answer(PermissionAnswer::Once),
        KeyCode::Char('s') if waits => answer(PermissionAnswer::ForRun),
        KeyCode::Char('n') if waits => keep(request, scroll, Some(String::new())),
        KeyCode::Right | KeyCode::Char('l') => {
            let next = pending.iter().find(|p| p.id > request).or(pending.first());
            match next {
                Some(p) if p.id != request => keep(p.id, 0, None),
                _ => keep(request, scroll, None),
            }
        }
        KeyCode::Left | KeyCode::Char('h') => {
            let back = pending.iter().rev().find(|p| p.id < request).or(pending.last());
            match back {
                Some(p) if p.id != request => keep(p.id, 0, None),
                _ => keep(request, scroll, None),
            }
        }
        _ => {
            if waits {
                scroll = scrolled(&key, scroll, scroll_max).unwrap_or(scroll);
            }
            keep(request, scroll, None)
        }
    }
}

/// `text` in rows of at most `width` columns, cut between characters: every space stays, so what is
/// approved is what is shown.
fn hard_wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = vec![String::new()];
    let mut used = 0;
    let mut one = [0; 4];
    for c in text.chars() {
        let w = text_width(c.encode_utf8(&mut one));
        if used + w > width && used > 0 {
            rows.push(String::new());
            used = 0;
        }
        rows.last_mut().expect("a row").push(c);
        used += w;
    }
    rows
}

/// The window of one permission request: the tool, the whole input and the three answers.
#[allow(clippy::too_many_arguments)]
fn permission_overlay(
    frame: &mut Frame,
    area: Rect,
    request: i64,
    scroll: u16,
    reason: Option<&str>,
    snap: &Snapshot,
    theme: &Theme,
    scroll_max: &Cell<u16>,
) {
    let popup = area.centered(Constraint::Max(110), Constraint::Percentage(90));
    let at = snap.permissions.iter().position(|p| p.id == request);
    let heading = match at {
        Some(n) => format!(
            " permission request #{request} · {} · {} of {} ",
            snap.permissions[n].issue_id,
            n + 1,
            snap.permissions.len()
        ),
        None => format!(" permission request #{request} "),
    };
    let block = Block::bordered()
        .title(heading)
        .title_style(theme.bold())
        .border_style(theme.warn());
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    let keys: Vec<Line> = match (at, reason) {
        (None, _) => vec![Line::styled(" Esc  close", theme.dim())],
        (Some(_), Some(text)) => {
            // the end of the text, where the cursor is
            let room = (inner.width as usize).saturating_sub(10);
            let skip = text.chars().count().saturating_sub(room);
            let tail: String = text.chars().skip(skip).collect();
            vec![
                Line::from(format!(" reason: {tail}▏")),
                Line::styled(" Enter  deny with this reason   Esc  back", theme.dim()),
            ]
        }
        (Some(_), None) => [
            " y  allow this call once",
            " s  allow this exact tool and input for the rest of this run",
            " n  deny with a reason the worker receives",
            " Esc  close without answering",
        ]
        .into_iter()
        .map(|l| Line::styled(l, theme.bold()))
        .collect(),
    };
    let [body, more, foot] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(keys.len() as u16),
    ])
    .areas(inner);
    let width = (body.width as usize).max(8);
    let text = match at {
        Some(n) => {
            let p = &snap.permissions[n];
            let mut text = vec![format!("tool: {}", visible_controls(&p.tool)), String::new()];
            text.extend(permission_lines(&p.input));
            text
        }
        None => vec![
            "This request no longer waits: it was answered, or its hook gave up.".into(),
            match snap.permissions.len() {
                0 => String::new(),
                n => format!("Left / Right shows the {n} that wait."),
            },
        ],
    };
    let lines: Vec<String> = text.iter().flat_map(|l| hard_wrap(l, width)).collect();
    let height = body.height as usize;
    let top = clamp_scroll(scroll_max, lines.len(), height, scroll);
    let below = lines.len().saturating_sub(top as usize + height);
    let shown: Vec<Line> = lines
        .into_iter()
        .skip(top as usize)
        .take(height)
        .map(Line::from)
        .collect();
    frame.render_widget(Paragraph::new(shown), body);
    if below > 0 {
        let note = format!("▼ {below} more lines below");
        frame.render_widget(Paragraph::new(Line::styled(note, theme.warn())), more);
    }
    frame.render_widget(Paragraph::new(keys), foot);
}

/// Draws the open window `mode`.
pub fn render(frame: &mut Frame, s: &Screen, mode: &Mode) {
    match mode {
        Mode::Answer {
            id,
            screen,
            text,
            walk,
        } => {
            answer_overlay(frame, s.body, id, screen, text.as_deref(), walk, s.snap, s.theme);
        }
        Mode::Permission {
            request,
            scroll,
            reason,
        } => permission_overlay(
            frame,
            s.body,
            *request,
            *scroll,
            reason.as_deref(),
            s.snap,
            s.theme,
            s.scroll_max,
        ),
        Mode::Questions(asking) => questions_overlay(frame, s.body, asking, s.snap, s.theme),
        Mode::Comment { comment, scroll } => {
            comment_modal(frame, s.body, comment, *scroll, s.theme, s.scroll_max);
        }
        Mode::Help { scroll } => help_view(frame, s.area, s.view, *scroll, s.theme, s.scroll_max),
        Mode::Gate { asked, back } => {
            gate_overlay(frame, s.body, asked, *back, s.snap, s.theme, s.scroll_max)
        }
        Mode::Normal | Mode::Input { .. } | Mode::Confirm { .. } => {}
    }
}

/// One held question with its options and their descriptions. The list scrolls so that the
/// highlighted option stays in view.
fn questions_overlay(frame: &mut Frame, area: Rect, asking: &Asking, snap: &Snapshot, theme: &Theme) {
    let popup = area.centered(Constraint::Max(104), Constraint::Length(24.min(area.height)));
    let ask = asking.current();
    let title = snap.issue(&asking.id).map(|i| i.title.as_str()).unwrap_or("");
    let heading = format!(
        " answer {} · question {} of {} · {title} ",
        asking.id,
        asking.answers.len() + 1,
        asking.asks.len()
    );
    let block = Block::bordered()
        .title(trunc(&heading, popup.width.saturating_sub(2) as usize))
        .title_style(theme.bold())
        .border_style(theme.accent());
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    let [body, foot] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
    let width = (body.width as usize).max(8);
    let wrapped = |text: &str, indent: usize| -> Vec<String> {
        wrap_text(text, width.saturating_sub(indent).max(1))
            .into_iter()
            .map(|l| format!("{:indent$}{}", "", plain(&l)))
            .collect()
    };
    let mut lines = Vec::new();
    if snap.blocked_on_prompt(&asking.id) {
        let note = "A permission prompt also waits in the pane: Esc, then `a`.";
        lines.extend(
            wrapped(note, 0)
                .into_iter()
                .map(|l| Line::styled(l, theme.warn())),
        );
    }
    lines.push(Line::styled(plain(&ask.header), theme.bold()));
    lines.extend(wrapped(&ask.question, 0).into_iter().map(Line::from));
    lines.push(Line::default());
    // the lines of the highlighted option, to keep them on screen
    let mut at = (lines.len(), lines.len());
    for (n, (label, description)) in ask.options.iter().enumerate() {
        let here = n == asking.cursor;
        let mark = if here { "▸" } else { " " };
        let tick = match ask.multi {
            true if asking.ticked.contains(&n) => "[x] ",
            true => "[ ] ",
            false => "",
        };
        let first = lines.len();
        let row = format!("{mark} {tick}{} {label}", n + 1);
        let style = if here { theme.accent() } else { theme.bold() };
        lines.extend(wrapped(&row, 0).into_iter().map(|l| Line::styled(l, style)));
        let text = wrapped(description, 4).into_iter();
        lines.extend(text.map(|l| Line::styled(l, theme.dim())));
        if here {
            at = (first, lines.len());
        }
    }
    let height = body.height as usize;
    // following: the end of the option if it fits, never above its first line
    let top = if asking.follow {
        at.1.saturating_sub(height).min(at.0)
    } else {
        asking.top.get().min(lines.len().saturating_sub(height))
    };
    asking.top.set(top);
    asking.unseen.set(at.0 < top || at.0 >= top + height);
    let shown: Vec<Line> = lines.into_iter().skip(top).take(height).collect();
    frame.render_widget(Paragraph::new(shown), body);
    let row = match &asking.text {
        Some(text) => {
            // the end of the text, where the cursor is
            let room = (foot.width as usize).saturating_sub(12);
            let skip = text.chars().count().saturating_sub(room);
            let tail: String = text.chars().skip(skip).collect();
            Line::from(format!(" answer: {tail}▏"))
        }
        None if ask.multi => Line::styled(
            " Space ticks an option · Enter sends the ticked ones",
            theme.dim(),
        ),
        None => Line::styled(" t types an answer of your own", theme.dim()),
    };
    frame.render_widget(Paragraph::new(row), foot);
}

/// The Inbox modal: header line fixed on top, the wrapped body scrolling below it.
fn comment_modal(
    frame: &mut Frame,
    area: Rect,
    c: &Comment,
    scroll: u16,
    theme: &Theme,
    scroll_max: &Cell<u16>,
) {
    let popup = area.centered(Constraint::Percentage(80), Constraint::Percentage(80));
    let block = Block::bordered()
        .title(" comment ")
        .title_bottom(" j/k scroll · Esc close (nothing is marked read) ")
        .border_style(theme.warn());
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    let [head, _gap, body] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    let header = format!(
        "#{} {} [{}] {} -> {}",
        c.id, c.issue_id, c.author, c.kind, c.to_lane
    );
    frame.render_widget(Paragraph::new(Line::styled(header, theme.bold())), head);
    let lines = wrap_text(&c.body, body.width as usize);
    let top = clamp_scroll(scroll_max, lines.len(), body.height as usize, scroll);
    let shown: Vec<Line> = lines
        .into_iter()
        .skip(top)
        .take(body.height as usize)
        .map(Line::from)
        .collect();
    frame.render_widget(Paragraph::new(shown), body);
}

/// A line of command output made safe to draw: control characters (an escape sequence, the carriage
/// return of a progress bar) become blanks, so the output cannot paint on the screen.
fn plain(line: &str) -> String {
    line.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The window of the gate in flight: who runs which gate for how long, the gates that are over, and the
/// newest lines the running gate printed. It reads the snapshot on every frame, so it stays current.
fn gate_overlay(
    frame: &mut Frame,
    area: Rect,
    asked: &IssueId,
    back: u16,
    snap: &Snapshot,
    theme: &Theme,
    scroll_max: &Cell<u16>,
) {
    use super::snapshot::parse_time;
    use super::views::steps::duration;
    let popup = area.centered(Constraint::Percentage(90), Constraint::Percentage(90));
    let live = snap.gate_live.as_ref();
    let heading = match live {
        Some(l) => format!(" gate {} · {} · {} · live ", l.gate, l.issue, l.kind),
        None => format!(" gate output · {asked} "),
    };
    let block = Block::bordered()
        .title(trunc(&heading, popup.width.saturating_sub(2) as usize))
        .title_style(theme.bold())
        .title_bottom(" j/k scroll · G follow · Esc close ")
        .border_style(theme.accent());
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    let Some(live) = live else {
        scroll_max.set(0);
        frame.render_widget(
            Paragraph::new(Line::styled(
                "No gate run is in flight: it is over, or klobuk serve is not running.",
                theme.dim(),
            )),
            inner,
        );
        return;
    };
    let since = |at: &str| match (parse_time(&snap.now), parse_time(at)) {
        (Some(now), Some(at)) => duration((now - at).whole_seconds().max(0)),
        _ => "-".into(),
    };
    let mut head = vec![Line::from(vec![
        Span::styled(format!("gate {} ", live.gate), theme.bold()),
        Span::styled(
            format!("running {}", since(&live.gate_started_at)),
            theme.accent(),
        ),
        Span::raw(format!(
            " · {} run of {}, started {} ago",
            live.kind,
            live.issue,
            since(&live.started_at)
        )),
    ])];
    if &live.issue != asked {
        head.push(Line::styled(
            format!("{asked} waits for the gate slot; this is the gate that holds it"),
            theme.warn(),
        ));
    }
    let done: Vec<String> = live
        .finished
        .iter()
        .map(|g| {
            format!(
                "{} {} {}",
                if g.ok { "✓" } else { "✗" },
                g.name,
                duration((g.duration_ms / 1000) as i64)
            )
        })
        .collect();
    let next: Vec<&str> = live
        .gates
        .iter()
        .skip(live.finished.len() + 1)
        .map(String::as_str)
        .collect();
    let done = if done.is_empty() {
        "nothing yet".to_string()
    } else {
        done.join(", ")
    };
    let next = if next.is_empty() {
        "nothing".to_string()
    } else {
        next.join(", ")
    };
    head.push(Line::styled(
        trunc(&format!("done: {done} · next: {next}"), inner.width as usize),
        theme.dim(),
    ));
    head.push(Line::styled("─".repeat(inner.width as usize), theme.dim()));
    let [top, body] =
        Layout::vertical([Constraint::Length(head.len() as u16), Constraint::Min(0)]).areas(inner);
    frame.render_widget(Paragraph::new(head), top);
    let lines: Vec<String> = live.tail.lines().map(plain).collect();
    let visible = body.height as usize;
    let max = lines.len().saturating_sub(visible).min(u16::MAX as usize);
    scroll_max.set(max as u16);
    let end = lines.len().saturating_sub((back as usize).min(max));
    let start = end.saturating_sub(visible);
    let shown: Vec<Line> = if lines.is_empty() {
        vec![Line::styled("(the gate has printed nothing yet)", theme.dim())]
    } else {
        lines[start..end]
            .iter()
            .map(|l| Line::raw(trunc(l, body.width as usize)))
            .collect()
    };
    frame.render_widget(Paragraph::new(shown), body);
}

/// The largest option number the pane shows (`  2. No, remove it`), 9 when it shows none.
fn option_count(screen: &str) -> u32 {
    options(screen).iter().map(|o| o.n).max().unwrap_or(9).clamp(1, 9)
}

/// The line above the pane text that says where the overlay is in the dialog, or `None` for the plain
/// one-key flow (one question, nothing to add).
fn dialog_note(screen: &str, walk: &Walk, theme: &Theme) -> Option<Line<'static>> {
    if walk.raw {
        return Some(Line::styled(
            "key mode: every key goes straight to the pane, ←/→/Tab too · k leaves it",
            theme.warn(),
        ));
    }
    let previews = has_previews(screen);
    match dialog_step(screen) {
        DialogStep::Question { tabs, index, .. } => {
            let mut note = format!("question {} of {}", index + 1, tabs.len());
            // before the picks, so that a long list of them cannot push it off the row
            if previews {
                note.push_str(" · previews: digits do not answer, ↑/↓ then Enter");
            }
            if !walk.picked.is_empty() {
                note.push_str(&format!(" · picked {}", walk.picked.join(", ")));
            }
            if walk.wait.as_ref().is_some_and(Wait::holds_keys) {
                note.push_str(" · waiting for Claude Code...");
            }
            Some(Line::styled(note, theme.bold()))
        }
        DialogStep::Single if previews => Some(Line::styled(
            "options with previews: digits do not answer, ↑/↓ then Enter",
            theme.bold(),
        )),
        DialogStep::Unmarked => Some(Line::styled(
            "several questions: answer them in the pane · k key mode",
            theme.warn(),
        )),
        DialogStep::Review { .. } => Some(Line::styled(
            "review page: 1 or Enter submits the answers, 2 cancels",
            theme.bold(),
        )),
        DialogStep::Single if !screen.trim().is_empty() && options(screen).is_empty() => Some(Line::styled(
            "not a known dialog shape: keys go straight to the pane · k key mode · t type a reply",
            theme.warn(),
        )),
        DialogStep::Single => None,
    }
}

/// `key text` pairs for the hint row of a window: key letters accent + bold, the words dim.
fn hint_row(theme: &Theme, pairs: &[(String, &str)]) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for (i, (key, text)) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled(key.clone(), theme.key()));
        spans.push(Span::styled(format!(" {text}"), theme.dim()));
    }
    Line::from(spans)
}

/// The hint row outside key mode and text entry: the arrows move, the keys named "answer" close the
/// window (or go on to the next question). A box too narrow for the long wording gets the short one.
fn answer_hints(theme: &Theme, screen: &str, tabbed: bool, width: u16) -> Line<'static> {
    if dialog_step(screen) == DialogStep::Unmarked {
        return hint_row(
            theme,
            &[
                ("↑/↓".into(), "move"),
                ("k".into(), "raw keys"),
                ("Esc".into(), "close, send nothing"),
            ],
        );
    }
    let n = option_count(screen);
    let answer = if has_previews(screen) {
        "Enter".to_string()
    } else if tabbed {
        // y and n answer no question tab
        format!("1-{n} Enter")
    } else {
        format!("1-{n} y n Enter")
    };
    let row = |keys: &str, typed: &str, close: &str| {
        let mut pairs = vec![("↑/↓".to_string(), "move"), (answer.clone(), "answer")];
        if tabbed {
            // a dialog with several questions offers key mode too
            pairs.push(("k".into(), keys));
        }
        pairs.push(("t".into(), typed));
        pairs.push(("Esc".into(), close));
        hint_row(theme, &pairs)
    };
    let long = row("raw keys", "type a reply", "close, send nothing");
    if long.width() <= width as usize {
        long
    } else {
        row("keys", "type", "close")
    }
}

/// The centred answer box: the worker's own screen, the last lines of its pane (that is where its
/// question and numbered choices are), and one row of key hints (or the reply being typed) under it.
#[allow(clippy::too_many_arguments)]
fn answer_overlay(
    frame: &mut Frame,
    area: Rect,
    id: &IssueId,
    screen: &str,
    text: Option<&str>,
    walk: &Walk,
    snap: &Snapshot,
    theme: &Theme,
) {
    let popup = area.centered(Constraint::Max(104), Constraint::Length(24.min(area.height)));
    let title = snap.issue(id).map(|i| i.title.as_str()).unwrap_or("");
    let heading = if title.is_empty() {
        format!(" answer {id} · worker pane, live ")
    } else {
        format!(" answer {id} · {title} · worker pane, live ")
    };
    let block = Block::bordered()
        .title(trunc(&heading, popup.width.saturating_sub(2) as usize))
        .title_style(theme.bold())
        .border_style(theme.accent());
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    let [body, hints] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
    let tabbed = !walk.raw && matches!(dialog_step(screen), DialogStep::Question { .. });
    let body = match text.is_none().then(|| dialog_note(screen, walk, theme)).flatten() {
        Some(note) => {
            let [note_row, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(body);
            frame.render_widget(Paragraph::new(note), note_row);
            rest
        }
        None => body,
    };
    let lines: Vec<&str> = screen.lines().collect();
    let tail = &lines[lines.len().saturating_sub(body.height as usize)..];
    let shown: Vec<Line> = if tail.is_empty() {
        vec![Line::styled("(reading the pane...)", theme.dim())]
    } else {
        tail.iter().map(|l| Line::from((*l).to_string())).collect()
    };
    frame.render_widget(Paragraph::new(shown), body);
    let row = match text {
        None if walk.raw => hint_row(
            theme,
            &[
                ("↑/↓ ←/→ Tab".into(), "move"),
                ("1-9 y n Enter".into(), "answer"),
                ("k".into(), "back"),
                ("Esc".into(), "close"),
            ],
        ),
        None => answer_hints(theme, screen, tabbed, hints.width),
        Some(buf) => Line::from(vec![
            Span::styled("reply: ", theme.key()),
            Span::raw(format!("{buf}▏")),
            Span::styled("  (Enter send · Esc close)", theme.dim()),
        ]),
    };
    frame.render_widget(Paragraph::new(row), hints);
}

/// Width of the key column of the help page.
const HELP_KEY_W: usize = 13;

/// The lines of one help column: a heading, its rows (key, then the explanation wrapped to `width`).
fn help_column(
    sections: &[&super::bindings::HelpSection],
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let text_w = width.saturating_sub(HELP_KEY_W + 2).max(10);
    let mut out = Vec::new();
    for (n, s) in sections.iter().enumerate() {
        if n > 0 {
            out.push(Line::raw(""));
        }
        out.push(Line::styled(s.title.to_string(), theme.bold()));
        for (key, help) in &s.items {
            let wrapped = wrap_text(help, text_w);
            for (i, line) in wrapped.into_iter().enumerate() {
                let lead = if i == 0 {
                    Span::styled(format!(" {key:<HELP_KEY_W$}"), theme.key())
                } else {
                    Span::raw(" ".repeat(HELP_KEY_W + 1))
                };
                out.push(Line::from(vec![
                    lead,
                    Span::raw(format!(" {}", line.trim_start())),
                ]));
            }
        }
    }
    out
}

/// The key reference page: a title row, two columns of grouped bindings generated from the table,
/// the symbols legend, and the key hints of the page itself.
fn help_view(frame: &mut Frame, area: Rect, view: View, scroll: u16, theme: &Theme, scroll_max: &Cell<u16>) {
    frame.render_widget(Clear, area);
    let [title, rule_top, body, legend, rule_bottom, hints] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    let left_text = " Keys · everything the TUI understands, in plain words";
    let right_text = "Esc close ";
    let gap = (area.width as usize).saturating_sub(text_width(left_text) + text_width(right_text));
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(left_text, theme.bold()),
            Span::raw(" ".repeat(gap)),
            Span::styled(right_text, theme.dim()),
        ])),
        title,
    );
    frame.render_widget(chrome::rule(area.width, theme), rule_top);

    let sections = super::bindings::help_sections();
    let weight = |s: &super::bindings::HelpSection| s.items.len() + 2;
    let total: usize = sections.iter().map(weight).sum();
    let (mut left, mut right) = (Vec::new(), Vec::new());
    let mut used = 0;
    for s in &sections {
        // A section goes left while the left column is still shorter than half of everything.
        if used + weight(s) / 2 < total / 2 {
            left.push(s);
        } else {
            right.push(s);
        }
        used += weight(s);
    }
    let [left_area, right_area] =
        Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(body);
    let left_lines = help_column(&left, left_area.width as usize, theme);
    let right_lines = help_column(&right, right_area.width as usize, theme);
    let top = clamp_scroll(
        scroll_max,
        left_lines.len().max(right_lines.len()),
        body.height as usize,
        scroll,
    );
    for (lines, rect) in [(left_lines, left_area), (right_lines, right_area)] {
        let shown: Vec<Line> = lines.into_iter().skip(top).take(rect.height as usize).collect();
        frame.render_widget(Paragraph::new(shown), rect);
    }

    let mut legend_spans = vec![Span::styled(" SYMBOLS", theme.bold())];
    for (mark, word) in Mark::LEGEND {
        legend_spans.push(Span::raw("   "));
        legend_spans.push(Span::styled(mark.glyph(), theme.mark(mark)));
        legend_spans.push(Span::raw(format!(" {word}")));
    }
    frame.render_widget(Paragraph::new(Line::from(legend_spans)), legend);
    frame.render_widget(chrome::rule(area.width, theme), rule_bottom);
    frame.render_widget(
        Paragraph::new(chrome::window_hints_line(
            &footer_hints(view, ModeKind::Help),
            theme,
        )),
        hints,
    );
}
