//! The Log view: what happened in the factory, one plain sentence per event, newest first.
//!
//! [`entries`] turns the events of the snapshot into [`Entry`] rows: a time, the issue, a symbol and a
//! sentence with dim details. Events that only repeat another line are left out (a claim, a status
//! comment, the rebasing step that the gate line folds in). An event kind the view does not know
//! renders as `<kind> <compact payload>`, so nothing is lost. The filter, the selection and the raw
//! JSON window are the [`State`]; keys are a pure function of it.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph};
use ratatui::Frame;

use klobuk_core::config_edit::CHANGE_EVENT;
use klobuk_core::run::{
    ANSWER_SENT, DIALOG_ASKED, DIALOG_CLOSED, OWNER_WAIT, PERMISSION_ANSWERED, PERMISSION_ASKED, RUN_LOST,
};
use klobuk_core::GateResult;
use klobuk_core::{Event, IssueId, IssueType, MergeItem};
use klobuk_core::{PLAN_FAILED, PLAN_FINISHED, PLAN_STARTED, PLAN_STEP_ENDED, PLAN_STEP_STARTED};

use crate::commands::config::display;
use crate::commands::merge::{GATES_REUSED, GATE_RERUN, PARKED, REVIEW_LINE_UNREAD, UNPARKED};
use crate::commands::repo::listed_first;
use crate::tui::app::{Action, View};
use crate::tui::bindings::{b, Binding, Group, Slot, HELP_MOVE, HELP_OPEN, NORMAL};
use crate::tui::snapshot::{move_selection, offset_of, parse_time, span_of, text_width, trunc, Snapshot};
use crate::tui::theme::{Mark, Theme};
use crate::tui::views::agents;
use crate::tui::views::queue::GATES_REUSED_TEXT;
use crate::worker::{COST_OFFSET, GO_ON, REOPENED, REOPENING, REOPEN_FAILED};
use crate::worker::{
    CUT_OFF_EARLY, START_CUT_OFF, VERIFY_RERUN, WORKSPACE_CLOSED, WORKSPACE_CLOSE_FAILED, WORKSPACE_LEFT_OPEN,
};
use crate::worker::{DIALOG_RETURNED, PROMPT_RESUBMITTED, PROMPT_UNCONFIRMED, PROMPT_UNSENT, RUN_VERIFIED};

/// The sentence of an empty log.
pub const EMPTY: &str = "Nothing has happened yet. Events appear here as the factory works.";
/// The sentence when the filter hides every event.
const NO_MATCH: &str = "Nothing matches the filter. Press Esc to clear it.";

/// Selection, filter and the raw JSON window.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub selected: usize,
    filter: String,
    /// Keys are text for the filter (`/` starts it, Enter keeps it, Esc clears it).
    typing: bool,
    /// The raw JSON of the selected event is open in a window.
    raw: bool,
}

impl State {
    /// Whether this view takes every key: typing a filter, or the raw JSON window is open (a window
    /// swallows keys like the app's other modals, so `q` or a digit does not act behind it).
    pub fn takes_every_key(&self) -> bool {
        self.typing || self.raw
    }
}

/// The filter text as typed.
#[cfg(test)]
pub fn filter(state: &State) -> &str {
    &state.filter
}

const LOG: &[View] = &[View::Log];

pub const BINDINGS: &[Binding] = &[
    b(
        "j / k",
        "move",
        HELP_MOVE,
        Group::Everywhere,
        LOG,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "g / G",
        "newest / oldest",
        "jump to the newest / oldest event",
        Group::Everywhere,
        LOG,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "/",
        "filter",
        "filter the log by issue id or text\n(Enter keeps it, Esc clears it)",
        Group::Everywhere,
        LOG,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "Enter",
        "open issue",
        HELP_OPEN,
        Group::Everywhere,
        LOG,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "J",
        "raw event",
        "show the raw JSON of the selected event\n(J or Esc closes it)",
        Group::Everywhere,
        LOG,
        NORMAL,
        Slot::Hint,
    ),
];

// ---------------------------------------------------------------------------------------------
// ROWS: EVENT KIND AND PAYLOAD TO SENTENCE
// ---------------------------------------------------------------------------------------------

/// The symbol in front of a sentence. Never the only carrier of meaning: each differs in shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sym {
    /// No symbol (the plan import line).
    None,
    Working,
    Needs,
    Review,
    Done,
    Waiting,
    /// A failure: `✗` in the danger style.
    Failed,
}

impl Sym {
    pub fn glyph(self) -> &'static str {
        match self {
            Sym::None => "",
            Sym::Working => Mark::Working.glyph(),
            Sym::Needs => Mark::Needs.glyph(),
            Sym::Review => Mark::Review.glyph(),
            Sym::Done => Mark::Done.glyph(),
            Sym::Waiting => Mark::Waiting.glyph(),
            Sym::Failed => "✗",
        }
    }

    fn style(self, theme: &Theme) -> Style {
        match self {
            Sym::None => Style::default(),
            Sym::Working => theme.mark(Mark::Working),
            Sym::Needs => theme.mark(Mark::Needs),
            Sym::Review => theme.mark(Mark::Review),
            Sym::Done => theme.mark(Mark::Done),
            Sym::Waiting => theme.mark(Mark::Waiting),
            Sym::Failed => theme.danger(),
        }
    }
}

/// One row of the Log.
#[derive(Debug, Clone)]
pub struct Entry<'a> {
    pub event: &'a Event,
    /// Local time of the event, `HH:MM:SS`.
    pub time: String,
    /// The issue column (blank for a plan import and for events without an issue).
    pub issue: Option<IssueId>,
    pub sym: Sym,
    /// The sentence before the first ` · `.
    pub head: String,
    /// The dim details after it.
    pub details: Vec<String>,
}

impl Entry<'_> {
    /// The whole sentence: the head and the details joined by ` · `.
    pub fn sentence(&self) -> String {
        let mut out = self.head.clone();
        for d in &self.details {
            out.push_str(" · ");
            out.push_str(d);
        }
        out
    }

    /// Whether the filter (already lower-cased) matches the issue, the kind or the sentence.
    fn matches(&self, needle: &str) -> bool {
        let issue = self
            .event
            .issue_id
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        format!("{issue} {} {}", self.event.kind, self.sentence())
            .to_lowercase()
            .contains(needle)
    }
}

/// What an event says, before the row is dressed.
struct Said {
    sym: Sym,
    head: String,
    details: Vec<String>,
    /// Whether the issue column shows the issue of the event.
    show_issue: bool,
}

fn said(sym: Sym, head: impl Into<String>, details: &[Option<String>]) -> Option<Said> {
    Some(Said {
        sym,
        head: head.into(),
        details: details.iter().flatten().cloned().collect(),
        show_issue: true,
    })
}

fn some(s: impl Into<String>) -> Option<String> {
    Some(s.into())
}

/// The first non-blank line of `s`.
fn first_line(s: &str) -> Option<String> {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(str::to_string)
}

fn text<'e>(e: &'e Event, key: &str) -> Option<&'e str> {
    e.payload.get(key).and_then(|v| v.as_str())
}

fn count(e: &Event, key: &str) -> Option<i64> {
    e.payload.get(key).and_then(|v| v.as_i64())
}

fn plural(n: i64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `12:41:07` in the local time zone of the snapshot.
fn clock(snap: &Snapshot, ts: &str) -> String {
    match parse_time(ts) {
        Some(t) => {
            let t = t.to_offset(offset_of(snap));
            format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second())
        }
        None => ts.get(11..19).unwrap_or(ts).to_string(),
    }
}

fn is_review(snap: &Snapshot, id: Option<&IssueId>) -> bool {
    id.and_then(|id| snap.issue(id))
        .is_some_and(|i| i.kind == IssueType::Review)
}

fn find_merge(snap: &Snapshot, merge_id: i64) -> Option<&MergeItem> {
    snap.queue
        .iter()
        .chain(&snap.merged_today)
        .find(|m| m.id == merge_id)
}

/// Which prompt a `run.prompt_*` event is about.
fn prompt_name(e: &Event) -> &'static str {
    if text(e, "what") == Some("start") {
        "start prompt"
    } else {
        "prompt"
    }
}

/// `worker started · <model> · <session name>`.
fn worker_started(snap: &Snapshot, e: &Event) -> Option<Said> {
    let issue = e.issue_id.as_ref()?;
    let model = snap.last_run(issue).and_then(|r| r.model.clone());
    let session = snap
        .issue(issue)
        .map(|i| agents::session_name(issue.as_str(), &i.title));
    said(Sym::Working, "worker started", &[model, session])
}

/// How the gates of one merge attempt ended.
enum Gates {
    /// The gates that ran and those their `paths` left out.
    Passed(Vec<String>, Vec<String>),
    Failed(Option<String>),
    Running,
    /// Stopped by the infrastructure: the item is queued to run them again, and that event has its line.
    Rerun,
}

/// The merge state a `merge.state` event moved to, for the merge item `merge_id`.
fn merge_to(e: &Event, merge_id: i64) -> Option<&str> {
    (e.kind == "merge.state" && count(e, "merge_id") == Some(merge_id))
        .then(|| text(e, "to"))
        .flatten()
}

/// The `merge.gates_reused` event of the attempt whose `gating` move is `snap.events[idx]`. The list is
/// newest first and the queue appends it right after that move, so it is among the newer events, before
/// the item's next `gating` move.
fn newer_reuse(snap: &Snapshot, idx: usize, merge_id: i64) -> Option<&Event> {
    for e in snap.events[..idx].iter().rev() {
        if merge_to(e, merge_id) == Some("gating") {
            return None;
        }
        if e.kind == GATES_REUSED && count(e, "merge_id") == Some(merge_id) {
            return Some(e);
        }
    }
    None
}

fn reused_after(snap: &Snapshot, idx: usize, merge_id: i64) -> bool {
    newer_reuse(snap, idx, merge_id).is_some()
}

/// How the gates after the rebase ended, for the `gating` event at `idx`. The newest attempt reads the
/// results of the merge item; an earlier attempt reads what the item did next (the item only keeps
/// the last attempt, so the names of an older one are gone).
fn gates_after(snap: &Snapshot, idx: usize, merge_id: i64) -> Gates {
    let newer = &snap.events[..idx];
    let stopped = newer
        .iter()
        .rev()
        .take_while(|e| merge_to(e, merge_id) != Some("gating"))
        .any(|e| e.kind == GATE_RERUN && count(e, "merge_id") == Some(merge_id));
    if stopped {
        return Gates::Rerun;
    }
    let later_attempt = newer.iter().any(|e| merge_to(e, merge_id) == Some("gating"));
    if !later_attempt {
        if let Some(item) = find_merge(snap, merge_id).filter(|m| !m.gate_results.is_empty()) {
            return match item.gate_results.iter().find(|g| g.failed()) {
                Some(bad) => Gates::Failed(Some(bad.name.clone())),
                None => {
                    let (skipped, ran): (Vec<&GateResult>, Vec<&GateResult>) =
                        item.gate_results.iter().partition(|g| g.skipped.is_some());
                    let names = |of: Vec<&GateResult>| of.iter().map(|g| g.name.clone()).collect();
                    Gates::Passed(names(ran), names(skipped))
                }
            };
        }
    }
    for e in newer.iter().rev() {
        match merge_to(e, merge_id) {
            Some("gating") => break,
            Some("reviewing" | "merging" | "merged" | "pr_open") => {
                return Gates::Passed(Vec::new(), Vec::new())
            }
            Some("failed" | "blocked" | "queued") => return Gates::Failed(None),
            _ => {}
        }
    }
    Gates::Running
}

/// What a `reviewing` to `failed` move was. A `changes` verdict that is sent back writes
/// `merge.sent_back` right after it (that line is the verdict); one that is not (the worker is still
/// running, or `review.max_rounds` is reached) leaves this move as the only trace of it. A reviewer
/// that could not start has its own line, and any other error is a failed merge with its reason.
fn reviewed_failed(snap: &Snapshot, idx: usize, e: &Event, reason: Option<String>) -> Option<Said> {
    for next in snap.events[..idx]
        .iter()
        .rev()
        .filter(|n| n.issue_id == e.issue_id)
    {
        match next.kind.as_str() {
            "merge.sent_back" | "merge.review_start_failed" => return None,
            "merge.state"
            | "merge.review_started"
            | "merge.enqueued"
            | "merge.requeued"
            | "merge.retried"
            | "merge.merged" => break,
            _ => {}
        }
    }
    let changes = merge_id_of(e)
        .and_then(|id| find_merge(snap, id))
        .and_then(|m| m.last_error.as_deref())
        .is_none_or(|err| err.starts_with("review asks for changes"));
    if changes {
        said(Sym::Review, "review verdict: changes", &[])
    } else {
        said(Sym::Failed, "merge failed", &[reason])
    }
}

fn merge_id_of(e: &Event) -> Option<i64> {
    count(e, "merge_id")
}

fn merge_state(snap: &Snapshot, idx: usize, e: &Event) -> Option<Said> {
    let merge_id = count(e, "merge_id")?;
    let item = find_merge(snap, merge_id);
    let reason = item.and_then(|m| m.last_error.as_deref()).and_then(first_line);
    match text(e, "to")? {
        // the gates of this attempt were not run: the verification had passed them on this commit
        "gating" if reused_after(snap, idx, merge_id) => {
            let head = newer_reuse(snap, idx, merge_id)
                .and_then(|e| text(e, "head"))
                .map(|h| h.chars().take(7).collect::<String>());
            // the item keeps the results of its latest attempt only
            let skipped: Vec<&str> = item
                .filter(|m| {
                    newer_reuse(snap, idx, merge_id).is_some_and(|e| e.payload["attempt"] == m.attempts)
                })
                .iter()
                .flat_map(|m| &m.gate_results)
                .filter(|g| g.skipped.is_some())
                .map(|g| g.name.as_str())
                .collect();
            let skipped = (!skipped.is_empty()).then(|| format!("{} skipped", skipped.join(", ")));
            said(Sym::Done, GATES_REUSED_TEXT, &[head, skipped])
        }
        // rebasing is folded into the gate line that follows it
        "gating" => match gates_after(snap, idx, merge_id) {
            Gates::Passed(ran, skipped) if ran.is_empty() && !skipped.is_empty() => said(
                Sym::Waiting,
                "gates skipped after rebase",
                &[Some(skipped.join(", "))],
            ),
            Gates::Passed(ran, skipped) => {
                let ran = (!ran.is_empty()).then(|| ran.join(", "));
                let skipped = (!skipped.is_empty()).then(|| format!("{} skipped", skipped.join(", ")));
                said(Sym::Done, "gates passed after rebase", &[ran, skipped])
            }
            Gates::Failed(Some(name)) => said(
                Sym::Failed,
                format!("merge failed · gate {name} after rebase"),
                &[],
            ),
            Gates::Failed(None) => said(Sym::Failed, "merge failed · gates after rebase", &[]),
            Gates::Running => said(Sym::Working, "gates running after rebase", &[]),
            Gates::Rerun => None,
        },
        // a failed gate has its line already, a reviewer's `changes` verdict has its own
        "failed" if text(e, "from") == Some("gating") => None,
        "failed" if text(e, "from") == Some("reviewing") => reviewed_failed(snap, idx, e, reason),
        "failed" => said(Sym::Failed, "merge failed", &[reason]),
        "blocked" => said(Sym::Needs, "merge blocked", &[reason]),
        "skipped" => said(Sym::Waiting, "merge skipped", &[]),
        _ => None,
    }
}

/// Whether `kind` says more about the state change `e`: an event of its run that came after it and
/// before the next change (the events are newest first).
fn marked(snap: &Snapshot, idx: usize, e: &Event, kind: &str) -> bool {
    snap.events[..idx]
        .iter()
        .rev()
        .filter(|o| o.run_id == e.run_id)
        .take_while(|o| o.kind != "run.state")
        .any(|o| o.kind == kind)
}

fn run_state(snap: &Snapshot, idx: usize, e: &Event) -> Option<Said> {
    let reviewer = is_review(snap, e.issue_id.as_ref());
    let reason = text(e, "reason").and_then(first_line);
    match text(e, "to")? {
        "working" => {
            if reviewer {
                return None;
            }
            let created = snap.events[idx + 1..]
                .iter()
                .any(|o| o.kind == "run.created" && o.run_id == e.run_id);
            match text(e, "from") {
                Some("starting") if created => None,
                Some("starting") | None => worker_started(snap, e),
                Some(_) => said(Sym::Working, "worker is working again", &[]),
            }
        }
        "starting" => (!reviewer)
            .then(|| said(Sym::Waiting, "worker is starting", &[]))
            .flatten(),
        // a worker that never came up is blocked with the start error as the reason (`block_start`);
        // the dialog case (`worker asked ...`) has no reason
        "blocked" if marked(snap, idx, e, OWNER_WAIT) => {
            said(Sym::Needs, "worker waits for your reply", &[reason])
        }
        "blocked" if reason.is_some() || text(e, "from") == Some("starting") => {
            said(Sym::Needs, "worker could not start", &[reason])
        }
        "blocked" => said(Sym::Needs, "worker asked a question and is waiting", &[]),
        "finishing" => (!reviewer)
            .then(|| said(Sym::Working, "worker finished and handed over its report", &[]))
            .flatten(),
        "verifying" => None,
        "succeeded" => {
            if reviewer {
                return None;
            }
            // `run.state` carries {from, to, reason} only; the counts were dropped from the contract
            said(Sym::Done, "run verified", &[some("queued for merge")])
        }
        "failed" if marked(snap, idx, e, RUN_LOST) => said(Sym::Failed, "worker session was lost", &[reason]),
        "failed" => said(Sym::Failed, "verification failed", &[reason]),
        "stalled" => said(Sym::Needs, "worker went quiet and may be stuck", &[reason]),
        "over_budget" => said(Sym::Needs, "worker is over its budget", &[reason]),
        "aborted" => said(Sym::Waiting, "run aborted", &[reason]),
        _ => None,
    }
}

fn issue_created(snap: &Snapshot, e: &Event) -> Option<Said> {
    let id = e.issue_id.as_ref()?;
    let issue = snap.issue(id);
    let from_plan =
        |source: &Option<String>, marker: &str| source.as_deref().is_some_and(|s| s.contains(marker));
    if let Some(i) = issue {
        if from_plan(&i.source, "#epic") {
            let tasks = snap
                .issues
                .iter()
                .filter(|t| t.parent_id.as_ref() == Some(id) && from_plan(&t.source, "#task-"))
                .count() as i64;
            return Some(Said {
                sym: Sym::None,
                head: format!(
                    "plan imported: epic {id} with {}",
                    plural(tasks, "issue", "issues")
                ),
                details: Vec::new(),
                show_issue: false,
            });
        }
        // a task of a plan whose epic line is in the log is part of that batch
        if from_plan(&i.source, "#task-") {
            let epic_logged = i.parent_id.as_ref().is_some_and(|p| {
                snap.events
                    .iter()
                    .any(|o| o.kind == "issue.created" && o.issue_id.as_ref() == Some(p))
            });
            if epic_logged {
                return None;
            }
        }
    }
    let title = text(e, "title").map(str::to_string);
    said(Sym::Waiting, "issue created", &[title])
}

fn comment_added(snap: &Snapshot, e: &Event) -> Option<Said> {
    let actor = e.actor.clone().unwrap_or_else(|| "someone".into());
    let kind = text(e, "type")?;
    // a reviewer's DECISION is the verdict the review lines already show
    let reviewer_lane = e
        .actor
        .as_deref()
        .and_then(|a| a.strip_prefix("agent:").or(Some(a)))
        .and_then(|a| a.parse::<IssueId>().ok());
    match kind {
        "QUESTION" => said(Sym::Needs, format!("{actor} asked a question"), &[]),
        "BLOCKER" => said(Sym::Needs, format!("{actor} reported a blocker"), &[]),
        "ANSWER" => said(Sym::Waiting, format!("{actor} answered a question"), &[]),
        "DECISION" if is_review(snap, reviewer_lane.as_ref()) => None,
        "DECISION" => said(Sym::Waiting, format!("{actor} recorded a decision"), &[]),
        "HANDOFF" => said(Sym::Waiting, format!("{actor} handed work over"), &[]),
        // STATUS and FYI comments restate an event that has its own line
        _ => None,
    }
}

fn issue_status(e: &Event) -> Option<Said> {
    let to = text(e, "to")?;
    let from = text(e, "from").map(|f| format!("was {f}"));
    // the other statuses restate the worker, review and merge lines
    let sym = match to {
        "blocked" => Sym::Needs,
        "backlog" | "ready" | "cancelled" => Sym::Waiting,
        _ => return None,
    };
    said(sym, format!("status changed to {to}"), &[from])
}

/// A compact rendering of a payload; empty for `{}` and `null`.
fn compact(payload: &serde_json::Value) -> String {
    match payload {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Object(m) if m.is_empty() => String::new(),
        other => other.to_string(),
    }
}

fn permission_asked(e: &Event) -> Option<Said> {
    let (n, tool) = (count(e, "id")?, text(e, "tool")?);
    // a request an earlier answer covers is recorded as allowed from the start
    if text(e, "state") == Some("pending") {
        said(Sym::Needs, format!("permission asked for {tool} (#{n})"), &[])
    } else {
        let head = format!("permission request #{n} allowed by an earlier answer ({tool})");
        said(Sym::Done, head, &[])
    }
}

fn permission_answered(e: &Event) -> Option<Said> {
    let n = count(e, "id")?;
    let (sym, what) = match text(e, "state")? {
        "denied" => (Sym::Needs, "denied"),
        "allowed_run" => (Sym::Done, "allowed for the rest of the run"),
        _ => (Sym::Done, "allowed once"),
    };
    said(sym, format!("permission request #{n} {what}"), &[])
}

/// The sentence of an event of `klobuk plan new`; a dry run says so on every line.
fn planning(e: &Event) -> Option<Said> {
    let dry = (e.payload["dry_run"] == true).then(|| "dry run, no issues".to_string());
    let step = || {
        format!(
            "planning step {}/{} {}",
            count(e, "number").unwrap_or(0),
            count(e, "of").unwrap_or(0),
            text(e, "step").unwrap_or("?")
        )
    };
    let cost = e.payload["cost_usd"].as_f64().map(|c| format!("${c:.3}"));
    let time = e.payload["seconds"].as_u64().map(span_of);
    match e.kind.as_str() {
        PLAN_STARTED => {
            let steps = count(e, "steps").map(|n| plural(n, "step", "steps"));
            said(Sym::Working, "planning started", &[dry, steps])
        }
        PLAN_STEP_STARTED => said(Sym::Working, format!("{} started", step()), &[dry]),
        PLAN_STEP_ENDED => {
            let (sym, how) = if e.payload["ok"] == true {
                (Sym::Done, "done")
            } else {
                (Sym::Failed, "failed")
            };
            said(sym, format!("{} {how}", step()), &[dry, time, cost])
        }
        PLAN_FINISHED => {
            let epic = text(e, "epic").map(|id| format!("epic {id}"));
            let issues = dry
                .is_none()
                .then(|| count(e, "created").map(|n| plural(n, "new issue", "new issues")))
                .flatten();
            said(Sym::Done, "planning finished", &[dry, epic, issues, time, cost])
        }
        _ => said(
            Sym::Failed,
            "planning failed",
            &[
                dry,
                text(e, "reason").map(str::to_string),
                text(e, "command").map(str::to_string),
            ],
        ),
    }
}

/// `gate <name> <what> · <why>`, for a gate run that the infrastructure stopped.
fn rerun_line(e: &Event, what: &str) -> Option<Said> {
    let gate = text(e, "gate").unwrap_or("?");
    said(
        Sym::Waiting,
        format!("gate {gate} {what}"),
        &[text(e, "why").map(str::to_string)],
    )
}

/// The sentence of `snap.events[idx]`, or `None` when the event only repeats another line.
fn describe(snap: &Snapshot, idx: usize) -> Option<Said> {
    let e = &snap.events[idx];
    match e.kind.as_str() {
        "run.created" => {
            let retried = snap.events[..idx]
                .iter()
                .any(|n| n.kind == "run.start_retry" && n.run_id == e.run_id);
            if retried || is_review(snap, e.issue_id.as_ref()) {
                None
            } else {
                worker_started(snap, e)
            }
        }
        "run.start_retry" => said(
            Sym::Working,
            "worker started",
            &[some("second attempt after a start timeout")],
        ),
        PROMPT_RESUBMITTED => said(
            Sym::Working,
            format!("{} was still in the input; pressed Enter again", prompt_name(e)),
            &[],
        ),
        PROMPT_UNSENT => said(
            Sym::Failed,
            format!(
                "{} stayed in the input after a second Enter; it was not submitted",
                prompt_name(e)
            ),
            &[],
        ),
        PROMPT_UNCONFIRMED => said(
            Sym::Needs,
            format!(
                "could not read the pane to confirm the {} was submitted",
                prompt_name(e)
            ),
            &[text(e, "error").and_then(first_line)],
        ),
        PLAN_STARTED | PLAN_STEP_STARTED | PLAN_STEP_ENDED | PLAN_FINISHED | PLAN_FAILED => planning(e),
        "run.state" => run_state(snap, idx, e),
        "run.stop" | "claim.taken" | "claim.released" => None,
        PERMISSION_ASKED => permission_asked(e),
        PERMISSION_ANSWERED => permission_answered(e),
        REOPENING => said(
            Sym::Waiting,
            "worker session is being reopened",
            &[text(e, "reason").and_then(first_line)],
        ),
        REOPENED => said(
            Sym::Working,
            "worker session reopened with the factory settings",
            &[],
        ),
        REOPEN_FAILED => said(
            Sym::Waiting,
            "worker session could not be reopened",
            &[text(e, "reason").and_then(first_line)],
        ),
        GO_ON => (e.payload["sent"] == true)
            .then(|| said(Sym::Working, "reopened worker told to go on", &[]))
            .flatten(),
        "merge.enqueued" => {
            // `run verified` already says it was queued
            let said_so = snap.events[idx + 1..].iter().any(|o| {
                o.kind == "run.state" && o.issue_id == e.issue_id && text(o, "to") == Some("succeeded")
            });
            if said_so {
                None
            } else {
                said(
                    Sym::Waiting,
                    "queued for merge",
                    &[text(e, "branch").map(str::to_string)],
                )
            }
        }
        "merge.state" => merge_state(snap, idx, e),
        "merge.review_started" => {
            let model = Some(snap.review_model.clone()).filter(|m| !m.is_empty());
            let round = count(e, "round").map(|n| format!("round {n}"));
            said(Sym::Review, "review started", &[model, round])
        }
        "merge.review_approved" => said(Sym::Review, "review verdict: approve", &[]),
        "merge.review_skipped" => said(
            Sym::Review,
            "review skipped",
            &[some("this patch was approved before")],
        ),
        REVIEW_LINE_UNREAD => said(
            Sym::Review,
            "verdict line not fully read",
            &[
                count(e, "round").map(|n| format!("round {n}")),
                text(e, "line").map(str::to_string),
            ],
        ),
        PARKED => {
            let files: Option<Vec<String>> = serde_json::from_value(e.payload["files"].clone()).ok();
            said(
                Sym::Needs,
                "approved, waiting: main has uncommitted changes",
                &[files.map(|f| listed_first(&f, 2))],
            )
        }
        UNPARKED => said(Sym::Done, "main is clean again, the merge goes on", &[]),
        "merge.sent_back" => said(Sym::Review, "review verdict: changes", &[]),
        VERIFY_RERUN => rerun_line(e, "was stopped, the verification runs again"),
        GATE_RERUN => rerun_line(e, "was stopped after the rebase, it runs again"),
        // a gate failure or a rebase conflict, sent to the worker: not a review verdict
        "run.fix_sent_back" => {
            let round = count(e, "round")
                .map(|n| format!(" (round {n})"))
                .unwrap_or_default();
            let head = match text(e, "headline") {
                Some(what) => format!("{what}, sent back to the worker{round}"),
                None => format!(
                    "sent back to the worker to fix a {}{round}",
                    text(e, "kind").unwrap_or("failure")
                ),
            };
            said(Sym::Working, head, &[])
        }
        "merge.review_start_failed" => said(
            Sym::Failed,
            "reviewer could not start",
            &[text(e, "cause").and_then(first_line)],
        ),
        "merge.merged" => {
            let sha = text(e, "head").map(|h| h.chars().take(7).collect::<String>());
            said(Sym::Done, format!("merged into {}", snap.branch), &[sha])
        }
        START_CUT_OFF => said(Sym::Failed, CUT_OFF_EARLY, &[]),
        WORKSPACE_CLOSED => said(
            Sym::Done,
            format!(
                "Herdr workspace {} closed (run had finished)",
                text(e, "workspace_id").unwrap_or("?")
            ),
            &[],
        ),
        WORKSPACE_CLOSE_FAILED => said(
            Sym::Failed,
            format!(
                "Herdr workspace {} is still open",
                text(e, "workspace_id").unwrap_or("?")
            ),
            &[text(e, "error").and_then(first_line)],
        ),
        WORKSPACE_LEFT_OPEN => said(
            Sym::Waiting,
            format!(
                "Herdr workspace {} is still open",
                text(e, "workspace_id").unwrap_or("?")
            ),
            &[text(e, "reason").and_then(first_line)],
        ),
        "merge.main_red" => said(
            Sym::Needs,
            "main is red after the merge",
            &[text(e, "gate").map(|g| format!("gate {g}"))],
        ),
        "merge.pr_opened" => said(
            Sym::Review,
            "pull request opened",
            &[count(e, "number").map(|n| format!("#{n}"))],
        ),
        "merge.requeued" => {
            let why = match text(e, "reason") {
                Some("main_moved") => "main moved on".to_string(),
                Some("worker_finished_again") => "the worker finished again".to_string(),
                Some(other) => other.replace('_', " "),
                None => String::new(),
            };
            said(
                Sym::Waiting,
                "back in the merge queue",
                &[(!why.is_empty()).then_some(why)],
            )
        }
        "merge.extra_round" => said(
            Sym::Waiting,
            "one extra review round given by you",
            &[count(e, "round").map(|r| format!("round {r}"))],
        ),
        "merge.retried" => said(
            Sym::Waiting,
            "merge retried by you",
            &[text(e, "from").map(|f| format!("was {f}"))],
        ),
        "issue.created" => issue_created(snap, e),
        "issue.updated" => said(Sym::Waiting, "issue edited", &[]),
        "issue.status" => issue_status(e),
        "comment.added" => comment_added(snap, e),
        "hook.denied" => {
            let why = match text(e, "reason") {
                Some("outside_scope") => Some("outside the file scope".to_string()),
                Some("outside_worktree") => Some("outside the worktree".to_string()),
                Some(other) => Some(other.replace('_', " ")),
                None => None,
            };
            said(
                Sym::Waiting,
                "worker edit denied",
                &[text(e, "file").map(str::to_string), why],
            )
        }
        "attention.reminded" => {
            let alert = e.payload.get("immediate").and_then(|v| v.as_bool()) == Some(true);
            let head = if alert {
                "alert: this issue needs you"
            } else {
                "reminder: this issue is waiting for you"
            };
            said(Sym::Needs, head, &[])
        }
        CHANGE_EVENT => said(
            Sym::Waiting,
            format!(
                "config {} {} -> {} ({})",
                text(e, "key").unwrap_or("?"),
                display(&e.payload["old"]),
                display(&e.payload["new"]),
                e.actor.as_deref().unwrap_or("someone")
            ),
            &[],
        ),
        "store.imported" => said(Sym::Waiting, "store imported from the JSONL export", &[]),
        // the gating line says it, and `run verified` is the verification's own line
        GATES_REUSED | RUN_VERIFIED => None,
        // bookkeeping: the state line, the comment or the BLOCKER of the same moment says it
        OWNER_WAIT | RUN_LOST | ANSWER_SENT | DIALOG_ASKED | DIALOG_RETURNED | DIALOG_CLOSED
        | "run.answer_unsent" | COST_OFFSET => None,
        "merge.review_held" if e.payload["lost_reviewer"].is_string() => {
            said(Sym::Waiting, "reviewer was lost; a new one will be started", &[])
        }
        kind => {
            let payload = compact(&e.payload);
            let head = if payload.is_empty() {
                kind.to_string()
            } else {
                format!("{kind} {payload}")
            };
            said(Sym::Waiting, head, &[])
        }
    }
}

/// The events of the snapshot as rows, newest first, without the ones that repeat another line.
pub fn entries(snap: &Snapshot) -> Vec<Entry<'_>> {
    (0..snap.events.len())
        .filter_map(|idx| {
            let e = &snap.events[idx];
            let s = describe(snap, idx)?;
            Some(Entry {
                event: e,
                time: clock(snap, &e.ts),
                issue: if s.show_issue { e.issue_id.clone() } else { None },
                sym: s.sym,
                head: s.head,
                details: s.details,
            })
        })
        .collect()
}

/// The rows the filter lets through.
fn shown<'a>(all: &'a [Entry<'a>], state: &State) -> Vec<&'a Entry<'a>> {
    let needle = state.filter.trim().to_lowercase();
    all.iter()
        .filter(|e| needle.is_empty() || e.matches(&needle))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// STATE
// ---------------------------------------------------------------------------------------------

/// Events the Log lists (the filter is not applied).
#[cfg(test)]
pub fn rows(snap: &Snapshot) -> usize {
    entries(snap).len()
}

/// The selected row among the rows the filter lets through.
#[cfg(test)]
pub fn selected(snap: &Snapshot, state: &State) -> usize {
    let all = entries(snap);
    state.selected.min(shown(&all, state).len().saturating_sub(1))
}

/// Moves or edits; anything that needs the app is an [`Action`].
pub fn handle_key(key: KeyEvent, snap: &Snapshot, state: &mut State) -> Action {
    if state.typing {
        type_key(key, state);
        return Action::None;
    }
    if state.raw {
        if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('J')) {
            state.raw = false;
        }
        return Action::None;
    }
    let all = entries(snap);
    let rows = shown(&all, state);
    let at = state.selected.min(rows.len().saturating_sub(1));
    match key.code {
        KeyCode::Char('/') => state.typing = true,
        KeyCode::Char('J') if !rows.is_empty() => state.raw = true,
        KeyCode::Enter => {
            return match rows.get(at) {
                None => Action::None,
                Some(row) => match &row.event.issue_id {
                    Some(id) => Action::OpenOnBoard(id.clone()),
                    None => Action::Status("this event belongs to no issue".into()),
                },
            };
        }
        KeyCode::Esc if !state.filter.is_empty() => {
            state.filter.clear();
            state.selected = 0;
        }
        _ => {
            if let Some(i) = move_selection(&key, at, rows.len()) {
                state.selected = i;
            }
        }
    }
    Action::None
}

/// While typing: text goes to the filter (also `q`, `t`, digits ...), Enter keeps it, Esc clears it.
fn type_key(key: KeyEvent, state: &mut State) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Esc => {
            state.filter.clear();
            state.typing = false;
        }
        KeyCode::Enter => {
            state.typing = false;
            return;
        }
        KeyCode::Backspace => {
            state.filter.pop();
        }
        KeyCode::Char('u') if ctrl => state.filter.clear(),
        KeyCode::Char('w') if ctrl => {
            let kept = state.filter.trim_end().rfind(' ').map_or(0, |at| at + 1);
            state.filter.truncate(kept);
        }
        KeyCode::Char(c) if !ctrl && !alt => state.filter.push(c),
        _ => return,
    }
    state.selected = 0; // the newest match
}

// ---------------------------------------------------------------------------------------------
// RENDER
// ---------------------------------------------------------------------------------------------

/// Columns in front of the issue: the marker (3), the time (8) and two spaces.
const LEAD: usize = 3 + 8 + 2;
/// Narrowest issue column (`asf-27`).
const ISSUE_MIN: usize = 6;

pub fn render(frame: &mut Frame, area: Rect, snap: &Snapshot, state: &State, theme: &Theme) {
    let all = entries(snap);
    if all.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::styled(format!(" {EMPTY}"), theme.dim())),
            area,
        );
        return;
    }
    let rows = shown(&all, state);
    let [head, _gap, body] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Min(0)]).areas(area);
    frame.render_widget(Paragraph::new(header(state, rows.len(), all.len(), theme)), head);
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::styled(format!(" {NO_MATCH}"), theme.dim())),
            body,
        );
        return;
    }
    let issue_w = all
        .iter()
        .filter_map(|e| e.issue.as_ref())
        .map(|i| text_width(i.as_str()))
        .max()
        .unwrap_or(0)
        .max(ISSUE_MIN);
    let items: Vec<ListItem> = rows
        .iter()
        .map(|e| ListItem::new(row_line(snap, e, issue_w, area.width as usize, theme)))
        .collect();
    let at = state.selected.min(rows.len() - 1);
    let mut list_state = ListState::default();
    list_state.select(Some(at));
    let list = List::new(items)
        .highlight_symbol(" ▸ ")
        .highlight_style(theme.selected());
    frame.render_stateful_widget(list, body, &mut list_state);
    if state.raw {
        raw_window(frame, area, rows[at].event, theme);
    }
}

/// `showing all issues · newest first · / filter by issue or text`, or the state of the filter.
fn header(state: &State, shown: usize, total: usize, theme: &Theme) -> Line<'static> {
    if state.typing || !state.filter.trim().is_empty() {
        let cursor = if state.typing { "▏" } else { "" };
        return Line::from(vec![
            Span::raw(format!(" showing {}{cursor}", state.filter)),
            Span::styled(format!(" · {shown} of {total} events · Esc clears"), theme.dim()),
        ]);
    }
    Line::from(vec![
        Span::styled(" showing all issues · newest first · ", theme.dim()),
        Span::styled("/", theme.key()),
        Span::styled(" filter by issue or text", theme.dim()),
    ])
}

/// One row, cut to `width` display columns.
fn row_line(snap: &Snapshot, e: &Entry, issue_w: usize, width: usize, theme: &Theme) -> Line<'static> {
    let issue = e.issue.as_ref().map(|i| snap.id_label(i)).unwrap_or_default();
    // only the row of a review issue is wider than the column; its sentence gives up the room
    let issue_w = issue_w.max(text_width(&issue));
    let glyph_w = if e.sym == Sym::None { 0 } else { 2 };
    let room = width.saturating_sub(LEAD + issue_w + 2 + glyph_w);
    let sentence = e.sentence();
    let cut = trunc(&sentence, room);
    // the cut is a prefix of the sentence (plus an ellipsis): the head ends where the first detail starts
    let head_len = if cut.starts_with(&e.head) {
        e.head.len()
    } else {
        cut.len()
    };
    let (head, details) = cut.split_at(head_len.min(cut.len()));
    let mut spans = vec![
        Span::styled(e.time.clone(), theme.dim()),
        Span::raw("  "),
        Span::styled(format!("{issue:<issue_w$}"), theme.bold()),
        Span::raw("  "),
    ];
    if e.sym != Sym::None {
        spans.push(Span::styled(e.sym.glyph(), e.sym.style(theme)));
        spans.push(Span::raw(" "));
    }
    spans.push(Span::raw(head.to_string()));
    if !details.is_empty() {
        spans.push(Span::styled(details.to_string(), theme.dim()));
    }
    Line::from(spans)
}

/// The raw JSON of one event in a window over the list.
fn raw_window(frame: &mut Frame, area: Rect, event: &Event, theme: &Theme) {
    let popup = area.centered(Constraint::Percentage(80), Constraint::Percentage(80));
    let block = Block::bordered()
        .title(format!(" raw event #{} · {} ", event.seq, event.kind))
        .title_bottom(" J or Esc closes ")
        .border_style(theme.accent());
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);
    let json =
        serde_json::to_string_pretty(event).unwrap_or_else(|e| format!("cannot render the event: {e}"));
    let all: Vec<&str> = json.lines().collect();
    let room = inner.height as usize;
    let mut lines: Vec<Line> = all
        .iter()
        .take(room)
        .map(|l| Line::raw(trunc(l, inner.width as usize)))
        .collect();
    if all.len() > room && room > 0 {
        let hidden = all.len() - room + 1;
        lines[room - 1] = Line::styled(format!("… {hidden} more lines"), theme.dim());
    }
    frame.render_widget(Paragraph::new(lines), inner);
}
