//! The Queue view: the merge queue as a pipeline. Every item that is not finished shows its five
//! stages (rebase, gates, review, merge, main gates); a failed or blocked item says why and which keys
//! act on it; under the queue, what merged today.
//!
//! The stages are a pure function of the merge item (its state, gate results, error) and of the review
//! events in the snapshot: [`stages`]. The view does no IO.

use std::collections::BTreeMap;

use klobuk_core::*;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

use super::steps::{
    duration, item_steps, run_gate_text, verification_steps, ItemSteps, Step, StepKind, StepMark,
    PATHS_SKIPPED,
};
use crate::commands::merge::GATES_REUSED;
use crate::tui::app::{Action, View};
use crate::tui::bindings::*;
use crate::tui::snapshot::{
    age, first_line, fit, move_selection, parked_reason, parse_time, text_width, trunc, wrap_text, Snapshot,
    PARKED_ADVICE, REVIEW_STARTED,
};
use crate::tui::theme::{Mark, Theme};

#[derive(Debug, Clone, Default)]
pub struct State {
    pub selected: usize,
    /// The selected item shows its steps under its row. Moving to another item folds it again.
    pub expanded: bool,
    /// The line of the open item the cursor is on (an earlier attempt, then a step); `None` is the item's
    /// own row.
    pub cursor: Option<usize>,
    /// Numbers of the earlier attempts of the selected item that are shown opened.
    pub opened: Vec<usize>,
    /// The selected row shows its validations instead of its steps.
    pub history: bool,
    /// Id of the validation of the history that shows its gates.
    pub validation: Option<i64>,
    /// The line of the open history the cursor is on. Ids, not indexes: a new record arrives on top.
    past: Option<Past>,
}

impl State {
    /// Selects item `i`; the steps of the item that was selected fold.
    fn select(&mut self, i: usize) {
        if i != self.selected {
            self.selected = i;
            self.fold();
        }
    }

    /// Closes everything under the selected row.
    fn fold(&mut self) {
        self.expanded = false;
        self.history = false;
        self.validation = None;
        self.past = None;
        self.cursor = None;
        self.opened.clear();
    }
}

/// Where the verification of a worker's finish stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The worker finished; the gate slot is taken.
    Waiting,
    Running,
    /// Red, and nobody works on it.
    Failed,
    /// Red, and the worker was sent back to fix it.
    SentBack,
}

/// A task whose verification is the newest thing that happened to it.
#[derive(Debug, Clone, Copy)]
struct Verification<'a> {
    run: &'a Run,
    phase: Phase,
    /// The recorded red run; `None` while a run waits or is in flight.
    last: Option<&'a Validation>,
    attempt: i64,
}

/// One row of the view.
#[derive(Debug, Clone, Copy)]
enum Row<'a> {
    Item(&'a MergeItem),
    Verify(Verification<'a>),
    Merged(&'a MergeItem),
}

impl<'a> Row<'a> {
    fn issue(&self) -> &'a IssueId {
        match self {
            Row::Item(m) | Row::Merged(m) => &m.issue_id,
            Row::Verify(v) => &v.run.issue_id,
        }
    }
}

fn verification<'a>(snap: &'a Snapshot, run: &'a Run) -> Option<Verification<'a>> {
    let records = snap.validations.get(&run.issue_id).map_or(&[][..], Vec::as_slice);
    let verifies = || records.iter().filter(|v| v.kind == ValidationKind::Verify);
    let in_flight = |phase| Verification {
        run,
        phase,
        last: None,
        attempt: verifies().count() as i64 + 1,
    };
    if snap.reverifying.contains(&run.issue_id) {
        return Some(in_flight(Phase::Waiting));
    }
    let phase = match run.state {
        RunState::Finishing => return Some(in_flight(Phase::Waiting)),
        RunState::Verifying => return Some(in_flight(Phase::Running)),
        RunState::Succeeded | RunState::Aborted => return None,
        RunState::Failed => Phase::Failed,
        _ => Phase::SentBack,
    };
    let last = verifies()
        .next()
        .filter(|v| !v.ok && v.run_id.as_deref() == Some(run.id.as_str()))?;
    Some(Verification {
        run,
        phase,
        last: Some(last),
        attempt: last.attempt,
    })
}

/// The rows of the view: the merge queue, the verifications that are not in it, then what merged today.
/// A verification that is newer than a failed queue item takes its place: a task has one row.
fn list(snap: &Snapshot) -> Vec<Row<'_>> {
    let mut newest: BTreeMap<&IssueId, &Run> = BTreeMap::new();
    for run in snap.all_runs.iter().chain(&snap.runs) {
        let kept = newest.entry(&run.issue_id).or_insert(run);
        if run.attempt >= kept.attempt {
            *kept = run;
        }
    }
    let live = |id: &IssueId| {
        snap.issue(id).is_some_and(|i| {
            i.kind != IssueType::Review && !matches!(i.status, Status::Done | Status::Cancelled)
        })
    };
    let verifications: Vec<Verification> = newest
        .into_iter()
        .filter(|(id, _)| live(id))
        .filter_map(|(_, run)| verification(snap, run))
        .filter(|v| {
            let Some(item) = snap.queue.iter().find(|m| m.issue_id == v.run.issue_id) else {
                return true;
            };
            match v.last {
                None => true,
                Some(last) => item.state == MergeState::Failed && last.finished_at > item.updated_at,
            }
        })
        .collect();
    snap.queue
        .iter()
        .filter(|m| !verifications.iter().any(|v| v.run.issue_id == m.issue_id))
        .map(Row::Item)
        .chain(verifications.iter().copied().map(Row::Verify))
        .chain(snap.merged_today.iter().map(Row::Merged))
        .collect()
}

/// A line under the open history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Past {
    Run(i64),
    Gate(i64, usize),
}

fn history_of<'a>(snap: &'a Snapshot, id: &IssueId) -> &'a [Validation] {
    snap.validations.get(id).map_or(&[], Vec::as_slice)
}

fn past_lines(history: &[Validation], open: Option<i64>) -> Vec<Past> {
    let mut out = Vec::new();
    for v in history {
        out.push(Past::Run(v.id));
        if open == Some(v.id) {
            out.extend((0..v.gates.len()).map(|g| Past::Gate(v.id, g)));
        }
    }
    out
}

/// A line the cursor can stand on under an open item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cursor {
    /// The folded line of earlier attempt `n`.
    Attempt(usize),
    /// Step `i` of the current attempt.
    Step(usize),
}

fn cursor_lines(steps: &ItemSteps) -> Vec<Cursor> {
    steps
        .earlier
        .iter()
        .map(|a| Cursor::Attempt(a.n))
        .chain((0..steps.steps.len()).map(Cursor::Step))
        .collect()
}

const QUEUE: &[View] = &[View::Queue];

pub const BINDINGS: &[Binding] = &[
    b(
        "j / k",
        "move",
        HELP_MOVE,
        Group::Everywhere,
        QUEUE,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "r",
        "retry",
        "try the failed or blocked merge again\nafter a fix",
        Group::Queue,
        QUEUE,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "e",
        "extra round",
        HELP_EXTRA_ROUND,
        Group::Queue,
        QUEUE,
        NORMAL,
        Slot::None,
    ),
    b(
        "v",
        "verify",
        HELP_VERIFY,
        Group::Queue,
        QUEUE,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "Enter",
        "steps",
        "open or fold the steps of the item;\non a step: the live gate output,\nthe output of a finished gate or\nthe reviewer verdict",
        Group::Queue,
        QUEUE,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "l / h",
        "open / fold",
        "open or fold the steps of the item\n(an earlier attempt opens into phases)",
        Group::Queue,
        QUEUE,
        NORMAL,
        Slot::None,
    ),
    b(
        "H",
        "history",
        "open or close the validations of the task;\nEnter opens one to its gates, a gate to its\noutput, Esc goes one level back",
        Group::Queue,
        QUEUE,
        NORMAL,
        Slot::None,
    ),
    b(
        "o",
        "gate output",
        "the full gate output of the item\nin a window",
        Group::Queue,
        QUEUE,
        NORMAL,
        Slot::None,
    ),
    b(
        "f",
        "focus reviewer",
        "focus the reviewer's own Herdr pane",
        Group::Queue,
        QUEUE,
        NORMAL,
        Slot::Hint,
    ),
];

/// What the Queue view says of an item whose gates were not run again (the Log view says it too).
pub const GATES_REUSED_TEXT: &str = "gates reused from verification";

pub const EMPTY: &str = "Queue is empty. A task arrives here when its worker finishes.";

/// The review events that say a reviewer was (or is) involved with an issue's branch.
const REVIEW_EVENTS: [&str; 3] = [REVIEW_STARTED, "merge.review_approved", "merge.review_skipped"];

/// The spinner frame of a running stage. The view has no clock, so it does not turn; the header's
/// spinner (drawn by the chrome) does.
const RUNNING: &str = "⠋";

/// What the review stage of a parked item says.
pub(super) const APPROVE: &str = "approve";

pub fn rows(snap: &Snapshot) -> usize {
    list(snap).len()
}

pub fn selected(snap: &Snapshot, state: &State) -> usize {
    state.selected.min(rows(snap).saturating_sub(1))
}

/// The issue of the selected item; the tests' `App::selected_issue` reads it (the keys use the item).
#[cfg(test)]
pub fn selected_issue(snap: &Snapshot, state: &State) -> Option<IssueId> {
    list(snap).get(selected(snap, state)).map(|r| r.issue().clone())
}

// ---------------------------------------------------------------------------------------------
// Stages
// ---------------------------------------------------------------------------------------------

/// Where an item is in one stage of the pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// `✓ <detail>`.
    Done(String),
    /// A spinner and the detail (`opus · round 1` for a review).
    Running(String),
    /// `✗ <what failed>` (a gate name, `conflict`, ...).
    Failed(String),
    /// Not reached yet: `○`.
    Pending,
    /// The stage does not apply (review is off for this item): `–`.
    NotNeeded,
    /// Behind a failure, so it will not run: `·`.
    After,
}

const HEADERS: [&str; COLUMNS] = ["verify", "rebase", "gates", "review", "merge", "main gates"];
/// `verify` and the five stages of the queue.
const COLUMNS: usize = 6;

/// Whether a reviewer was involved with the branch of `id`: a review issue or a review event.
pub(super) fn review_seen(snap: &Snapshot, id: &IssueId) -> bool {
    snap.review_of.values().any(|l| &l.reviews == id)
        || snap
            .events
            .iter()
            .any(|e| e.issue_id.as_ref() == Some(id) && REVIEW_EVENTS.contains(&e.kind.as_str()))
}

/// The round of the review of `id` that is running: the review issue's link first, then the newest
/// `merge.review_started` event.
pub(super) fn review_round(snap: &Snapshot, id: &IssueId) -> Option<i64> {
    snap.review_of
        .values()
        .find(|l| &l.reviews == id)
        .and_then(|l| l.round)
        .or_else(|| {
            snap.events
                .iter()
                .find(|e| e.kind == REVIEW_STARTED && e.issue_id.as_ref() == Some(id))
                .and_then(|e| e.payload["round"].as_i64())
        })
}

/// Whether `[review] required` or one of the issue's labels in `[review] on_labels` asks for a
/// reviewer, or one was involved already.
fn review_wanted(snap: &Snapshot, id: &IssueId) -> bool {
    snap.review_asked(id) || review_seen(snap, id)
}

/// The review stage of an item that has not reached its review: not reached yet, or `–` when no
/// review will happen (`[review] required` is off and no label asks for one).
fn review_ahead(snap: &Snapshot, item: &MergeItem) -> Stage {
    review_ahead_of(snap, &item.issue_id)
}

fn review_ahead_of(snap: &Snapshot, id: &IssueId) -> Stage {
    if review_wanted(snap, id) {
        Stage::Pending
    } else {
        Stage::NotNeeded
    }
}

/// The review stage of an item that is past it: done when a reviewer was involved, else it was off.
fn review_behind(snap: &Snapshot, item: &MergeItem) -> Stage {
    if review_seen(snap, &item.issue_id) {
        Stage::Done("done".into())
    } else {
        Stage::NotNeeded
    }
}

/// The main-gates stage of an item that has not merged: to come, or `–` when `[merge] verify_main_after`
/// is off and no gate will ever run on main.
fn main_ahead(snap: &Snapshot) -> Stage {
    if snap.verify_main_after {
        Stage::Pending
    } else {
        Stage::NotNeeded
    }
}

/// Whether the gates of the item's latest attempt were not run because the worker's verification had
/// passed them on this very commit (`[merge] reuse_verification`). The event names the attempt, so an
/// older reuse is not read into a later attempt that ran the gates.
pub(super) fn gates_reused(snap: &Snapshot, item: &MergeItem) -> bool {
    snap.events.iter().any(|e| {
        e.kind == GATES_REUSED && e.payload["merge_id"] == item.id && e.payload["attempt"] == item.attempts
    })
}

fn gates_done(snap: &Snapshot, item: &MergeItem) -> Stage {
    let all = item.gate_results.len();
    let skipped = item.gate_results.iter().filter(|g| g.skipped.is_some()).count();
    if gates_reused(snap, item) {
        return Stage::Done(match skipped {
            0 => "reused".into(),
            s => format!("reused, {s} skip"),
        });
    }
    match (all, skipped) {
        (0, _) => Stage::Done("done".into()),
        (n, 0) => Stage::Done(format!("{n} of {n}")),
        (n, s) if n == s => Stage::Done(ALL_SKIPPED.into()),
        (n, s) => Stage::Done(format!("{}, {s} skip", n - s)),
    }
}

/// The gates cell of an item none of whose gates had a changed file to check: nothing passed.
const ALL_SKIPPED: &str = "[-] skipped";

/// The failing gate the item stopped at. `klobuk merge retry` clears the error but keeps the gate results,
/// and a rebase or scope failure keeps them too, so a failed gate is only the cause when the error says
/// so (`gate `<name>` failed …`, `commands/merge.rs`). An item with no error at all falls back to the
/// first failing gate.
fn failed_gate(item: &MergeItem) -> Option<&GateResult> {
    let bad = |name: Option<&str>| {
        item.gate_results
            .iter()
            .find(|g| g.failed() && name.is_none_or(|n| g.name == n))
    };
    match item.last_error.as_deref().and_then(first_line) {
        None => bad(None),
        Some(error) => {
            let name = error.strip_prefix("gate `")?.split('`').next()?;
            bad(Some(name)).or_else(|| bad(None))
        }
    }
}

/// The stage a failed or blocked item stopped at, and what to call it. The queue records no stage, so
/// it is read from the gate results and from the text of the error (`commands/merge.rs`).
fn failure(item: &MergeItem) -> (usize, String) {
    if let Some(bad) = failed_gate(item) {
        return (1, bad.name.clone());
    }
    let error = item.last_error.as_deref().and_then(first_line).unwrap_or("");
    let at = |stage: usize, what: &str| (stage, what.to_string());
    if error.starts_with("rebase of") && error.contains("conflicts in") {
        at(0, "conflict")
    } else if error.starts_with("rebase failed")
        || error.starts_with("cannot sync")
        || error.starts_with("worktree ")
    {
        at(0, "rebase")
    } else if error.contains("outside scope") {
        at(1, "scope")
    } else if error.starts_with("review asks for changes") || error.contains("asked for changes") {
        at(2, "changes")
    } else if error.starts_with("cannot start") || error.contains("reviewer") || error.contains("max_rounds")
    {
        at(2, "review")
    } else if error.contains("fast-forward") || error.starts_with("main checkout") {
        at(3, "merge")
    } else if item.gate_results.is_empty() {
        at(0, "error")
    } else {
        at(3, "error")
    }
}

/// The five stages of `item`, in pipeline order: rebase, gates, review, merge, main gates.
pub fn stages(snap: &Snapshot, item: &MergeItem) -> [Stage; 5] {
    use Stage::*;
    let done = || Done("done".into());
    let main = main_ahead(snap);
    match item.state {
        MergeState::Queued => [Pending, Pending, review_ahead(snap, item), Pending, main],
        MergeState::Rebasing => [
            Running("rebasing".into()),
            Pending,
            review_ahead(snap, item),
            Pending,
            main,
        ],
        MergeState::Gating => [
            done(),
            Running("running".into()),
            review_ahead(snap, item),
            Pending,
            main,
        ],
        MergeState::Reviewing if snap.parked_files(item).is_some() => [
            done(),
            gates_done(snap, item),
            Done(APPROVE.into()),
            Pending,
            main,
        ],
        MergeState::Reviewing => {
            let mut detail = snap.review_model.clone();
            if let Some(round) = review_round(snap, &item.issue_id) {
                detail.push_str(&format!(" · round {round}"));
            }
            [done(), gates_done(snap, item), Running(detail), Pending, main]
        }
        MergeState::PrOpen => [
            done(),
            gates_done(snap, item),
            review_behind(snap, item),
            Running("PR open".into()),
            main,
        ],
        MergeState::Merging => [
            done(),
            gates_done(snap, item),
            review_behind(snap, item),
            Running("merging".into()),
            main,
        ],
        MergeState::Merged => [
            done(),
            gates_done(snap, item),
            review_behind(snap, item),
            done(),
            // a red main is a fact whatever the config says now; green only if it was checked
            if item.last_error.is_some() {
                Failed("main red".into())
            } else if snap.verify_main_after {
                done()
            } else {
                NotNeeded
            },
        ],
        MergeState::Skipped => [After, After, After, After, After],
        MergeState::Failed | MergeState::Blocked => {
            let (at, what) = failure(item);
            let before = |i: usize| match i {
                0 => done(),
                1 => gates_done(snap, item),
                _ => review_behind(snap, item),
            };
            std::array::from_fn(|i| match i.cmp(&at) {
                std::cmp::Ordering::Less => before(i),
                std::cmp::Ordering::Equal => Failed(what.clone()),
                std::cmp::Ordering::Greater => After,
            })
        }
    }
}

/// The text and style of one stage cell.
fn cell(stage: &Stage, theme: &Theme) -> (String, Style) {
    match stage {
        Stage::Done(t) if t == ALL_SKIPPED => (t.clone(), theme.dim()),
        Stage::Done(t) => (format!("✓ {t}"), theme.dim()),
        Stage::Running(t) => (format!("{RUNNING} {t}"), theme.accent()),
        Stage::Failed(t) => (format!("✗ {t}"), theme.danger()),
        Stage::Pending => ("○".into(), Style::default()),
        Stage::NotNeeded => ("–".into(), theme.dim()),
        Stage::After => ("·".into(), theme.dim()),
    }
}

/// The symbol of a queue row.
fn item_mark(snap: &Snapshot, item: &MergeItem) -> Mark {
    match item.state {
        _ if snap.parked_files(item).is_some() => Mark::Needs,
        MergeState::Failed | MergeState::Blocked => Mark::Needs,
        MergeState::Queued => Mark::Waiting,
        MergeState::Merged | MergeState::Skipped => Mark::Done,
        _ => Mark::Review,
    }
}

fn needs_a_fix(item: &MergeItem) -> bool {
    matches!(item.state, MergeState::Failed | MergeState::Blocked)
}

// ---------------------------------------------------------------------------------------------
// Failed tests
// ---------------------------------------------------------------------------------------------

/// The names of the tests that failed, from cargo's output: the `test <name> ... FAILED` lines, the
/// `---- <name> stdout ----` headings and the `failures:` list, each once, in order of appearance.
pub fn failed_tests(output: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        if !name.is_empty() && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    };
    let (mut in_list, mut listed) = (false, false);
    for line in output.lines() {
        let t = line.trim();
        if in_list {
            if line.starts_with("    ") && !t.is_empty() && !t.contains(' ') {
                push(t);
                listed = true;
                continue;
            }
            if t.is_empty() && !listed {
                continue;
            }
            in_list = false;
        }
        if t == "failures:" {
            (in_list, listed) = (true, false);
        } else if let Some(name) = t
            .strip_prefix("test ")
            .and_then(|r| r.strip_suffix(" ... FAILED"))
        {
            push(name);
        } else if let Some(name) = t
            .strip_prefix("---- ")
            .and_then(|r| r.strip_suffix(" stdout ----"))
        {
            push(name);
        }
    }
    names
}

/// `2 tests failed: a, b`, from the failing gate's output (else from the error); `None` without names.
fn failed_tests_line(item: &MergeItem) -> Option<String> {
    let source = failed_gate(item)
        .map(|g| g.tail.as_str())
        .or(item.last_error.as_deref())?;
    let names = failed_tests(source);
    let n = names.len();
    (n > 0).then(|| {
        format!(
            "{n} test{} failed: {}",
            if n == 1 { "" } else { "s" },
            names.join(", ")
        )
    })
}

// ---------------------------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------------------------

/// Columns of the queue table. Every width includes the two blanks that follow the cell.
struct Cols {
    id: usize,
    /// Columns in front of the branch: margin, selection marker, symbol, id and the gap after it.
    lead: usize,
    branch: usize,
    stages: [usize; COLUMNS],
    age: usize,
}

impl Cols {
    /// Where the first stage starts, and so where the lines under an item are indented.
    fn indent(&self) -> usize {
        self.lead + self.branch
    }

    fn total(&self) -> usize {
        self.indent() + self.stages.iter().sum::<usize>() + self.age
    }
}

/// The widths of the table at `avail` columns: the mockup's when there is room, then as narrow as the
/// content allows, then as narrow as the cells can be cut.
fn layout(avail: usize, entries: &[Entry], id: usize) -> Cols {
    const GAP: usize = 2;
    const WANT: [usize; COLUMNS] = [10, 12, 12, 18, 12, 12];
    let widest = |i: usize| {
        entries
            .iter()
            .map(|e| text_width(&e.cells[i].0))
            .chain([text_width(HEADERS[i])])
            .max()
            .unwrap_or(0)
            + GAP
    };
    let branch_len = entries.iter().map(|e| text_width(&e.branch)).max().unwrap_or(0);
    let age = entries
        .iter()
        .map(|e| text_width(&e.age))
        .chain([6])
        .max()
        .unwrap_or(6);
    let lead = 1 + 2 + 2 + id + GAP;
    // [branch, verify, rebase, gates, review, merge, main gates]
    let mut w = [branch_len + 6, 0, 0, 0, 0, 0, 0];
    let mut content_min = [branch_len + GAP, 0, 0, 0, 0, 0, 0];
    for i in 0..COLUMNS {
        w[i + 1] = WANT[i].max(widest(i));
        content_min[i + 1] = widest(i);
    }
    let mut cut_min = [10, 8, 8, 8, 8, 8, 8];
    // a gates cell that speaks of a skip is not cut: `✓ 2, …` would read as two gates passed of two
    cut_min[3] = entries
        .iter()
        .map(|e| &e.cells[2].0)
        .filter(|t| t.contains("skip"))
        .map(|t| text_width(t) + GAP)
        .fold(cut_min[3], usize::max);
    let last_min = [6, 4, 4, 4, 4, 4, 4];
    let order = [0, 1, 4, 3, 6, 5, 2];
    for min in [content_min, cut_min, last_min] {
        for i in order {
            let excess = (lead + w.iter().sum::<usize>() + age).saturating_sub(avail);
            if excess == 0 {
                break;
            }
            let floor = min[i].min(w[i]);
            w[i] -= excess.min(w[i] - floor);
        }
    }
    Cols {
        id,
        lead,
        branch: w[0],
        stages: [w[1], w[2], w[3], w[4], w[5], w[6]],
        age,
    }
}

/// One row with everything the table prints, before it is laid out.
struct Entry {
    issue: IssueId,
    branch: String,
    mark: Mark,
    cells: [(String, Style); COLUMNS],
    age: String,
}

fn entry(snap: &Snapshot, row: &Row, theme: &Theme) -> Option<Entry> {
    match row {
        Row::Merged(_) => None,
        Row::Item(item) => {
            // only `merge enqueue --force` queues a branch no run ever verified
            let verified = if item.run_id.is_none() {
                Stage::NotNeeded
            } else {
                Stage::Done("done".into())
            };
            let [a, b, c, d, e] = stages(snap, item);
            Some(Entry {
                issue: item.issue_id.clone(),
                branch: item.branch.clone(),
                mark: item_mark(snap, item),
                cells: [verified, a, b, c, d, e].map(|s| cell(&s, theme)),
                age: age(&snap.now, &item.updated_at),
            })
        }
        Row::Verify(v) => {
            let (mark, verify, rest) = match v.phase {
                Phase::Waiting => (Mark::Waiting, Stage::Pending, Stage::Pending),
                Phase::Running => (Mark::Review, Stage::Running("running".into()), Stage::Pending),
                Phase::Failed | Phase::SentBack => {
                    let what = v
                        .last
                        .and_then(|l| l.gates.iter().find(|g| g.failed()))
                        .map_or_else(|| "checks".to_string(), |g| g.name.clone());
                    let mark = if v.phase == Phase::Failed {
                        Mark::Needs
                    } else {
                        Mark::Waiting
                    };
                    (mark, Stage::Failed(what), Stage::After)
                }
            };
            let since = v
                .last
                .map(|l| l.finished_at.as_str())
                .or(v.run.last_seen_at.as_deref())
                .unwrap_or(&v.run.started_at);
            let review = review_ahead_of(snap, &v.run.issue_id);
            let review = if rest == Stage::Pending {
                review
            } else {
                rest.clone()
            };
            let main = if rest == Stage::Pending {
                main_ahead(snap)
            } else {
                rest.clone()
            };
            Some(Entry {
                issue: v.run.issue_id.clone(),
                branch: v.run.branch.clone(),
                mark,
                cells: [verify, rest.clone(), rest.clone(), review, rest, main].map(|s| cell(&s, theme)),
                age: age(&snap.now, since),
            })
        }
    }
}

/// `text` cut to `n` columns and followed by the two blanks of the gap.
fn cut(text: &str, n: usize) -> String {
    format!("{}  ", fit(text, n.saturating_sub(2)))
}

fn header_line(cols: &Cols, title: &str, theme: &Theme) -> Line<'static> {
    let mut spans = vec![
        Span::raw(" "),
        Span::styled(fit(title, cols.indent() - 1), theme.bold()),
    ];
    for (i, h) in HEADERS.iter().enumerate() {
        spans.push(Span::styled(cut(h, cols.stages[i]), theme.dim()));
    }
    Line::from(spans)
}

fn item_line(
    e: &Entry,
    cols: &Cols,
    (selected, open): (bool, bool),
    avail: usize,
    theme: &Theme,
) -> Line<'static> {
    let mut spans = vec![
        Span::raw(marker(selected, open)),
        Span::styled(format!("{} ", e.mark.glyph()), theme.mark(e.mark)),
        Span::styled(fit(e.issue.as_str(), cols.id), theme.bold()),
        Span::raw("  "),
        Span::raw(cut(&e.branch, cols.branch)),
    ];
    for (i, (text, style)) in e.cells.iter().enumerate() {
        spans.push(Span::styled(cut(text, cols.stages[i]), *style));
    }
    spans.push(Span::styled(format!("{:>w$}", e.age, w = cols.age), theme.dim()));
    let used: usize = spans.iter().map(|s| s.width()).sum();
    spans.push(Span::raw(" ".repeat(avail.saturating_sub(used))));
    let line = Line::from(spans);
    if selected {
        line.style(theme.selected())
    } else {
        line
    }
}

/// What a failed or blocked item whose worker was sent back waits for.
enum Next {
    /// The worker is on it: nothing to do.
    Fixing,
    /// Nobody is on it, and why.
    Owner(String),
    /// The review rounds are used up: `r` would be refused until there is one more.
    Spent(String),
    /// Its worker has finished again: `klobuk serve` verifies the failed run by itself.
    Verifying,
}

/// The dim lines under a parked item: why it waits and what to do about it.
fn parked_lines(files: &[String], cols: &Cols, avail: usize, theme: &Theme) -> Vec<Line<'static>> {
    let room = avail.saturating_sub(cols.indent()).max(1);
    [
        (
            format!("approved, waiting: {}", parked_reason(files)),
            theme.dim(),
        ),
        (format!("you must act: {PARKED_ADVICE}"), theme.warn()),
    ]
    .into_iter()
    .map(|(text, style)| {
        Line::from(vec![
            Span::raw(" ".repeat(cols.indent())),
            Span::styled(trunc(&text, room), style),
        ])
    })
    .collect()
}

/// What happens next to a failed or blocked item; `None` when its own error and keys say it.
fn next_step(snap: &Snapshot, item: &MergeItem) -> Option<Next> {
    let error = item.last_error.as_deref().unwrap_or("");
    // the two texts of the queue: changes asked, and no further reviewer at the round limit
    let spent = error.contains("[review] max_rounds is");
    let changes = spent || error.starts_with("review asks for changes");
    if snap.reverifying.contains(&item.issue_id) {
        return Some(Next::Verifying);
    }
    match snap.run_for(&item.issue_id).map(|r| r.state) {
        Some(RunState::Starting | RunState::Working | RunState::Finishing | RunState::Verifying) => {
            Some(if loop_stopped(snap) {
                Next::Owner(LOOP_STOPPED.into())
            } else {
                Next::Fixing
            })
        }
        Some(RunState::Blocked | RunState::Stalled | RunState::OverBudget) => {
            Some(Next::Owner("the worker waits for you; see the Inbox".into()))
        }
        _ if !changes && !snap.rounds_spent(&item.issue_id) => None,
        _ => {
            let max = snap.review_max_rounds;
            // an extra round moves the limit: what `rounds_spent` counts is the answer then
            let last_round = max > 0
                && !snap.extra_rounds.contains_key(&item.issue_id)
                && review_round(snap, &item.issue_id).map_or(spent, |r| r >= i64::from(max));
            let limit = snap.rounds_spent(&item.issue_id) || snap.review_asked(&item.issue_id) && last_round;
            Some(if limit {
                // r alone would only be refused
                Next::Spent(snap.rounds_step(&item.issue_id))
            } else {
                Next::Owner("no worker is on it; fix in the worktree, then r".into())
            })
        }
    }
}

fn loop_stopped(snap: &Snapshot) -> bool {
    snap.serve.as_ref().is_some_and(|s| !s.state.is_running())
}

const LOOP_STOPPED: &str = "klobuk serve is not running; press S";

const VERIFYING: &str = "the verification is on its way; you have nothing to do";

const FIXING: &str = "the worker is fixing it; you have nothing to do";

/// ` ▸ ` on the selected row, ` ▾ ` when it is open.
fn marker(selected: bool, open: bool) -> &'static str {
    match (selected, open) {
        (true, true) => " ▾ ",
        (true, false) => " ▸ ",
        _ => "   ",
    }
}

/// The lines under a verification row: the gate in flight, or why it is red and whose turn it is.
fn verify_lines(
    snap: &Snapshot,
    v: &Verification,
    cols: &Cols,
    avail: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let room = avail.saturating_sub(cols.indent()).max(1);
    let attempt = v.attempt;
    let note = v.last.and_then(|l| l.note.as_deref()).unwrap_or("");
    let texts = match v.phase {
        Phase::Waiting | Phase::Running => {
            let mut text = run_gate_text(snap, v.run).unwrap_or_default();
            if attempt > 1 {
                text.push_str(&format!(" · attempt {attempt}"));
            }
            vec![text]
        }
        Phase::Failed => vec![
            format!("verification failed · attempt {attempt} · {note}"),
            "you must act: fix in the worktree, then finish again or press v".to_string(),
        ],
        Phase::SentBack => vec![
            format!("sent back to the worker · attempt {attempt} · {note}"),
            match v.run.state {
                // nobody would verify the next finish
                RunState::Working | RunState::Starting if loop_stopped(snap) => {
                    format!("you must act: {LOOP_STOPPED}")
                }
                RunState::Working | RunState::Starting => FIXING.to_string(),
                _ => "you must act: the worker waits for you; see the Inbox".to_string(),
            },
        ],
    };
    texts
        .into_iter()
        .map(|t| {
            Line::from(vec![
                Span::raw(" ".repeat(cols.indent())),
                Span::styled(trunc(&t, room), theme.dim()),
            ])
        })
        .collect()
}

/// The dim lines under a failed or blocked item: the error with the attempt, the failed tests when
/// the gate output has them, and the keys that act on it.
fn detail_lines(
    snap: &Snapshot,
    item: &MergeItem,
    cols: &Cols,
    avail: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let indent = cols.indent();
    let room = avail.saturating_sub(indent).max(1);
    let pad = || Span::raw(" ".repeat(indent));
    let next = next_step(snap, item);
    let error = item
        .last_error
        .as_deref()
        .and_then(first_line)
        .unwrap_or("no error recorded")
        .trim_end_matches(':');
    let attempt = format!(" · attempt {}", item.attempts);
    let error = format!(
        "{}{attempt}",
        trunc(error, room.saturating_sub(text_width(&attempt)))
    );
    let mut lines = vec![Line::from(vec![pad(), Span::styled(error, theme.dim())])];
    if let Some(tests) = failed_tests_line(item) {
        lines.push(Line::from(vec![
            pad(),
            Span::styled(trunc(&tests, room), theme.dim()),
        ]));
    }
    match &next {
        Some(Next::Fixing) => {
            if let Some(round) = snap.given_round(&item.issue_id) {
                lines.push(Line::from(vec![
                    pad(),
                    Span::styled(trunc(&round, room), theme.dim()),
                ]));
            }
            lines.push(Line::from(vec![
                pad(),
                Span::styled(trunc(FIXING, room), theme.dim()),
            ]));
        }
        Some(Next::Verifying) => lines.push(Line::from(vec![
            pad(),
            Span::styled(trunc(VERIFYING, room), theme.dim()),
        ])),
        Some(Next::Owner(why)) => lines.push(Line::from(vec![
            pad(),
            Span::styled(trunc(&format!("you must act: {why}"), room), theme.warn()),
        ])),
        // wrapped: at 80 columns a cut line would lose what the key does
        Some(Next::Spent(why)) => lines.extend(
            wrap_text(&format!("you must act: {why}"), room)
                .into_iter()
                .map(|part| Line::from(vec![pad(), Span::styled(part, theme.warn())])),
        ),
        None => {}
    }
    let fixing = matches!(next, Some(Next::Fixing | Next::Verifying));
    let spent = matches!(next, Some(Next::Spent(_)));
    let keys: Vec<(&str, &str)> = [
        ("r", " retry after a fix"),
        ("v", " verify the run again"),
        ("Enter", " steps"),
        ("o", " full gate output"),
    ]
    .into_iter()
    // while the worker is on it, neither is the next step
    .filter(|(k, _)| !(fixing && matches!(*k, "r" | "v")) && !(spent && *k == "r"))
    .collect();
    let plain = keys
        .iter()
        .map(|(k, t)| format!("{k}{t}"))
        .collect::<Vec<_>>()
        .join(" · ");
    let mut spans = vec![pad()];
    if text_width(&plain) <= room {
        for (i, (k, t)) in keys.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" · ", theme.dim()));
            }
            spans.push(Span::styled(*k, theme.key()));
            spans.push(Span::styled(*t, theme.dim()));
        }
    } else {
        spans.push(Span::styled(trunc(&plain, room), theme.dim()));
    }
    lines.push(Line::from(spans));
    lines
}

/// `review approved` or `no review (review was off)`, then the state of main: `main red`, or
/// `gates on main green` when `[merge] verify_main_after` ran them. With it off nothing checked main,
/// so nothing is said about it (as in the mockup's rows without a main part).
fn merged_text(snap: &Snapshot, item: &MergeItem) -> String {
    let review = if review_seen(snap, &item.issue_id) {
        "review approved"
    } else {
        "no review (review was off)"
    };
    if item.last_error.is_some() {
        format!("{review} · main red")
    } else if snap.verify_main_after {
        format!("{review} · gates on main green")
    } else {
        review.to_string()
    }
}

fn merged_line(
    snap: &Snapshot,
    item: &MergeItem,
    id: usize,
    edge: usize,
    (selected, open): (bool, bool),
    theme: &Theme,
) -> Line<'static> {
    let sha: String = item.head_sha.as_deref().unwrap_or("-").chars().take(7).collect();
    let ago = format!("{} ago", age(&snap.now, &item.updated_at));
    let used = 3 + 2 + id + 2 + 7 + 2;
    let room = edge.saturating_sub(used + text_width(&ago) + 2).max(1);
    let text = fit(&merged_text(snap, item), room);
    let text_style = if item.last_error.is_some() {
        theme.danger()
    } else {
        Style::default()
    };
    let line = Line::from(vec![
        Span::raw(marker(selected, open)),
        Span::styled("✓ ", theme.mark(Mark::Done)),
        Span::styled(fit(item.issue_id.as_str(), id), theme.bold()),
        Span::raw("  "),
        Span::raw(format!("{sha:<7}  ")),
        Span::styled(text, text_style),
        Span::raw("  "),
        Span::styled(ago, theme.dim()),
    ]);
    if selected {
        line.style(theme.selected())
    } else {
        line
    }
}

/// The glyph and style of a step mark.
fn step_mark(mark: StepMark, theme: &Theme) -> (&'static str, Style) {
    match mark {
        StepMark::Done => ("[x]", theme.ok()),
        StepMark::Running => ("[>]", theme.accent()),
        StepMark::Waiting => ("[ ]", Style::default()),
        StepMark::Failed => ("[!]", theme.danger()),
        StepMark::Skipped => ("[-]", theme.dim()),
    }
}

/// One line of a step list: `indent`, a cursor, the mark, the label and, at the right edge, the note and
/// the time (the one of a running step counts up with the snapshot's clock).
fn step_line(
    snap: &Snapshot,
    step: &Step,
    under: usize,
    on_cursor: bool,
    avail: usize,
    theme: &Theme,
) -> Line<'static> {
    let (glyph, style) = step_mark(step.mark, theme);
    let time = step.seconds(snap).map(duration).unwrap_or_default();
    let right = match (step.note.is_empty(), time.is_empty()) {
        (true, true) => String::new(),
        (false, true) => step.note.clone(),
        (true, false) => time,
        (false, false) => format!("{}  {time}", step.note),
    };
    let lead = under + 2 + 4;
    let right_w = text_width(&right);
    let room = avail.saturating_sub(lead + right_w + 2).max(8);
    let label = fit(&step.label, room.min(text_width(&step.label).max(1)));
    let gap = avail.saturating_sub(lead + text_width(&label) + right_w);
    let mut line = Line::from(vec![
        Span::raw(" ".repeat(under)),
        Span::raw(if on_cursor { "▸ " } else { "  " }),
        Span::styled(format!("{glyph} "), style),
        Span::raw(label),
        Span::raw(" ".repeat(gap)),
        Span::styled(
            right,
            if step.mark == StepMark::Failed {
                theme.danger()
            } else {
                theme.dim()
            },
        ),
    ]);
    if on_cursor {
        line = line.style(theme.selected());
    }
    line
}

/// The lines under the row of the open item, and the index (among them) of the one the cursor is on.
fn open_lines(
    snap: &Snapshot,
    item: &MergeItem,
    state: &State,
    cols: &Cols,
    avail: usize,
    theme: &Theme,
) -> (Vec<Line<'static>>, Option<usize>) {
    let steps = item_steps(snap, item);
    let under = cols.lead;
    let room = avail.saturating_sub(under + 2).max(1);
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut at = None;
    let mut index = 0;
    let mut head = format!("attempt {}", steps.attempt);
    if let Some(secs) = steps.elapsed {
        head.push_str(&format!(" · {}", duration(secs)));
    }
    out.push(Line::from(vec![
        Span::raw(" ".repeat(under)),
        Span::styled(trunc(&head, room), theme.dim()),
    ]));
    for a in &steps.earlier {
        let on_cursor = state.cursor == Some(index);
        if on_cursor {
            at = Some(out.len());
        }
        let open = state.opened.contains(&a.n);
        let text = format!("{} {}", if open { "▾" } else { "▸" }, a.text);
        let mut line = Line::from(vec![
            Span::raw(" ".repeat(under)),
            Span::styled(fit(&text, room), theme.dim()),
        ]);
        if on_cursor {
            line = line.style(theme.selected());
        }
        out.push(line);
        if open {
            out.extend(
                a.phases
                    .iter()
                    .map(|p| step_line(snap, p, under + 4, false, avail, theme)),
            );
        }
        index += 1;
    }
    for step in &steps.steps {
        let on_cursor = state.cursor == Some(index);
        if on_cursor {
            at = Some(out.len());
        }
        out.push(step_line(snap, step, under, on_cursor, avail, theme));
        index += 1;
    }
    (out, at)
}

/// The steps of a verification row, and the index of the cursor line among them.
fn verification_open(
    snap: &Snapshot,
    v: &Verification,
    state: &State,
    cols: &Cols,
    avail: usize,
    theme: &Theme,
) -> (Vec<Line<'static>>, Option<usize>) {
    let steps = verification_steps(snap, &v.run.issue_id, v.last);
    let under = cols.lead;
    let mut out: Vec<Line<'static>> = steps
        .iter()
        .enumerate()
        .map(|(i, s)| step_line(snap, s, under, state.cursor == Some(i), avail, theme))
        .collect();
    let at = state.cursor.filter(|c| *c < out.len());
    if out.is_empty() {
        out.push(Line::from(vec![
            Span::raw(" ".repeat(under)),
            Span::styled("no gate has reported yet", theme.dim()),
        ]));
    }
    (out, at)
}

/// How many lines of a gate's output the open history shows; `Enter` on the gate shows all of it.
const TAIL_SHOWN: usize = 3;

/// The validations of a task, newest first, the open one with its gates.
fn history_lines(
    snap: &Snapshot,
    id: &IssueId,
    state: &State,
    under: usize,
    avail: usize,
    theme: &Theme,
) -> (Vec<Line<'static>>, Option<usize>) {
    let history = history_of(snap, id);
    let dim = |indent: usize, text: &str| {
        let room = avail.saturating_sub(indent).max(1);
        Line::from(vec![
            Span::raw(" ".repeat(indent)),
            Span::styled(trunc(text, room), theme.dim()),
        ])
    };
    if history.is_empty() {
        return (vec![dim(under + 2, "no validation recorded")], None);
    }
    let mut out = Vec::new();
    let mut at = None;
    let find = |id: i64| history.iter().find(|v| v.id == id);
    for past in past_lines(history, state.validation) {
        let on_cursor = state.past == Some(past);
        if on_cursor {
            at = Some(out.len());
        }
        match past {
            Past::Run(r) => {
                let Some(v) = find(r) else { continue };
                let open = if state.validation == Some(r) { "▾" } else { "▸" };
                let head: String = v.head.as_deref().unwrap_or("-").chars().take(7).collect();
                let mut step = step_of(
                    format!("{open} {} · attempt {} · {head}", v.kind, v.attempt),
                    v.ok,
                    seconds_between(&v.started_at, &v.finished_at),
                );
                step.note = format!("{} ago", age(&snap.now, &v.finished_at));
                out.push(step_line(snap, &step, under, on_cursor, avail, theme));
                if state.validation == Some(r) {
                    if let Some(note) = &v.note {
                        out.push(dim(under + 8, note));
                    }
                }
            }
            Past::Gate(r, g) => {
                let Some(gate) = find(r).and_then(|v| v.gates.get(g)) else {
                    continue;
                };
                let mut step = step_of(
                    format!("gate {}", gate.name),
                    gate.ok,
                    Some((gate.duration_ms / 1000) as i64),
                );
                if gate.attempts > 1 {
                    step.note = format!("reruns {}", gate.attempts - 1);
                }
                if gate.skipped.is_some() {
                    (step.mark, step.note, step.took) = (StepMark::Skipped, PATHS_SKIPPED.into(), None);
                }
                out.push(step_line(snap, &step, under + 4, on_cursor, avail, theme));
                let lines: Vec<&str> = gate.tail.trim_end().lines().collect();
                for line in &lines[lines.len().saturating_sub(TAIL_SHOWN)..] {
                    out.push(dim(under + 12, line));
                }
            }
        }
    }
    (out, at)
}

fn step_of(label: String, ok: bool, took: Option<i64>) -> Step {
    Step {
        kind: StepKind::Check(label.clone()),
        mark: if ok { StepMark::Done } else { StepMark::Failed },
        label,
        note: String::new(),
        took,
        since: None,
    }
}

fn seconds_between(from: &str, to: &str) -> Option<i64> {
    Some((parse_time(to)? - parse_time(from)?).whole_seconds().max(0))
}

pub fn render(frame: &mut Frame, area: Rect, snap: &Snapshot, state: &State, theme: &Theme) {
    let avail = area.width as usize;
    let rows = list(snap);
    let entries: Vec<Entry> = rows.iter().filter_map(|r| entry(snap, r, theme)).collect();
    let id_w = rows
        .iter()
        .map(|r| text_width(r.issue().as_str()))
        .max()
        .unwrap_or(0);
    let cols = layout(avail, &entries, id_w);
    let sel = selected(snap, state);
    let edge = if entries.is_empty() {
        avail
    } else {
        cols.total().min(avail)
    };

    let mut lines: Vec<Line> = Vec::new();
    let mut block = (0, 0);
    let mut cursor_line = None;
    if entries.is_empty() {
        lines.push(Line::styled(format!(" {EMPTY}"), theme.dim()));
    } else {
        lines.push(header_line(
            &cols,
            &format!("IN THE QUEUE ({})", entries.len()),
            theme,
        ));
        lines.push(Line::raw(""));
    }
    let mut merged_heading = false;
    let mut entry = entries.iter();
    for (i, row) in rows.iter().enumerate() {
        if matches!(row, Row::Merged(_)) && !merged_heading {
            merged_heading = true;
            if entries.is_empty() {
                lines.push(Line::raw(""));
            }
            lines.push(Line::from(vec![
                Span::raw(" "),
                Span::styled(
                    format!("MERGED TODAY ({})", snap.merged_today.len()),
                    theme.bold(),
                ),
            ]));
            lines.push(Line::raw(""));
        }
        let start = lines.len();
        let selected = i == sel;
        let history = selected && state.history;
        let open = selected && state.expanded && !history;
        match row {
            Row::Merged(m) => {
                lines.push(merged_line(snap, m, id_w, edge, (selected, history), theme));
            }
            Row::Item(item) => {
                let e = entry.next().expect("one entry per queued row");
                lines.push(item_line(e, &cols, (selected, open || history), avail, theme));
                if needs_a_fix(item) {
                    lines.extend(detail_lines(snap, item, &cols, avail, theme));
                } else if let Some(files) = snap.parked_files(item) {
                    lines.extend(parked_lines(&files, &cols, avail, theme));
                } else if let Some(round) = snap
                    .given_round(&item.issue_id)
                    .filter(|_| !matches!(item.state, MergeState::Merged | MergeState::Skipped))
                {
                    let indent = cols.indent();
                    let room = avail.saturating_sub(indent).max(1);
                    lines.push(Line::from(vec![
                        Span::raw(" ".repeat(indent)),
                        Span::styled(trunc(&round, room), theme.dim()),
                    ]));
                }
                if open {
                    let (steps, at) = open_lines(snap, item, state, &cols, avail, theme);
                    cursor_line = at.map(|a| lines.len() + a);
                    lines.extend(steps);
                } else if !needs_a_fix(item) && gates_reused(snap, item) {
                    let indent = cols.indent();
                    let room = avail.saturating_sub(indent).max(1);
                    lines.push(Line::from(vec![
                        Span::raw(" ".repeat(indent)),
                        Span::styled(trunc(GATES_REUSED_TEXT, room), theme.dim()),
                    ]));
                }
            }
            Row::Verify(v) => {
                let e = entry.next().expect("one entry per verification row");
                lines.push(item_line(e, &cols, (selected, open || history), avail, theme));
                lines.extend(verify_lines(snap, v, &cols, avail, theme));
                if open {
                    let (steps, at) = verification_open(snap, v, state, &cols, avail, theme);
                    cursor_line = at.map(|a| lines.len() + a);
                    lines.extend(steps);
                }
            }
        }
        if history {
            let (past, at) = history_lines(snap, row.issue(), state, cols.lead, avail, theme);
            cursor_line = at.map(|a| lines.len() + a);
            lines.extend(past);
        }
        if selected {
            block = (start, lines.len());
        }
        if !matches!(row, Row::Merged(_)) || history {
            lines.push(Line::raw(""));
        }
    }

    // Keep the selected item (all its lines, as far as they fit) on screen.
    let height = area.height as usize;
    let mut top = block.1.saturating_sub(height).min(block.0);
    if let Some(at) = cursor_line {
        top = top.min(at).max((at + 1).saturating_sub(height));
    }
    frame.render_widget(Paragraph::new(lines).scroll((top as u16, 0)), area);
}

// ---------------------------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------------------------

/// One gate as the output window shows it: its verdict and exit code, then the tail it kept.
fn gate_section(g: &GateResult) -> String {
    if let Some(reason) = &g.skipped {
        return format!("gate {}: skipped\n{reason}\n", g.name);
    }
    let verdict = if g.ok { "ok" } else { "FAILED" };
    let exit = g.exit_code.map_or_else(|| "none".to_string(), |c| c.to_string());
    let mut out = format!("gate {}: {verdict} (exit {exit})\n", g.name);
    if !g.tail.trim().is_empty() {
        out.push_str(g.tail.trim_end());
        out.push('\n');
    }
    out
}

/// The gate output of an item as one text: the error, whether the gates were reused from the
/// verification, then every gate with its exit code and tail.
fn gate_output(snap: &Snapshot, item: &MergeItem) -> String {
    let mut out = String::new();
    if let Some(e) = &item.last_error {
        out.push_str(e.trim_end());
        out.push_str("\n\n");
    }
    if gates_reused(snap, item) {
        out.push_str(GATES_REUSED_TEXT);
        out.push_str("\n\n");
    }
    for g in &item.gate_results {
        out.push_str(&gate_section(g));
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// A window of the merge queue with `body`, titled by the issue.
fn window(id: i64, issue: &IssueId, at: &str, body: String) -> Action {
    Action::OpenComment(Comment {
        id,
        issue_id: issue.clone(),
        author: "merge queue".into(),
        kind: CommentType::Status,
        to_lane: LANE_HUMAN.to_string(),
        body,
        reply_to: None,
        resolved_at: None,
        created_at: at.to_string(),
    })
}

fn open_text(item: &MergeItem, body: String) -> Action {
    window(item.id, &item.issue_id, &item.updated_at, body)
}

/// The output of the gate `name` of `item`: from the gates of the run in flight that are over, or from
/// the results of its last run.
fn finished_gate_output(snap: &Snapshot, item: &MergeItem, name: &str) -> Option<String> {
    if let Some(live) = snap
        .gate_live
        .as_ref()
        .filter(|l| l.kind == "merge" && l.issue == item.issue_id && item.state == MergeState::Gating)
    {
        let g = live.finished.iter().find(|g| g.name == name)?;
        let verdict = if g.ok { "ok" } else { "FAILED" };
        let mut out = format!(
            "gate {}: {verdict} ({})\n",
            g.name,
            duration((g.duration_ms / 1000) as i64)
        );
        if !g.tail.trim().is_empty() {
            out.push_str(g.tail.trim_end());
            out.push('\n');
        }
        return Some(out);
    }
    item.gate_results
        .iter()
        .find(|g| g.name == name)
        .map(gate_section)
}

/// What the status line says of a skipped step that has no recorded reason to show yet.
fn skipped_text(id: &IssueId, name: &str) -> String {
    format!("{id}: gate {name} skipped, no changed file matches its paths")
}

/// What `Enter` does on a step of the open item.
fn activate_step(snap: &Snapshot, item: &MergeItem, step: &Step) -> Action {
    let id = &item.issue_id;
    match (&step.kind, step.mark) {
        (StepKind::Gate(_), StepMark::Running) => Action::OpenGate(id.clone()),
        (StepKind::Gate(name), StepMark::Done | StepMark::Failed) => {
            match finished_gate_output(snap, item, name) {
                Some(body) => open_text(item, body),
                None => Action::Status(format!("{id}: no output kept for gate {name}")),
            }
        }
        (StepKind::Gate(name), StepMark::Skipped) if step.note == PATHS_SKIPPED => {
            // while the gates run, the item still holds the results of an earlier attempt
            let skipped = item
                .gate_results
                .iter()
                .find(|g| &g.name == name && g.skipped.is_some() && item.state != MergeState::Gating);
            match skipped {
                Some(g) => open_text(item, gate_section(g)),
                None => Action::Status(skipped_text(id, name)),
            }
        }
        (StepKind::Review, _) => match snap.verdicts.get(id) {
            Some(v) => Action::OpenComment(v.clone()),
            None => match item
                .last_error
                .as_deref()
                .filter(|e| e.starts_with("review asks for changes"))
            {
                Some(error) => open_text(item, error.to_string()),
                None => Action::Status(format!("{id}: the reviewer has given no verdict yet")),
            },
        },
        _ if !step.note.is_empty() => Action::Status(format!("{id}: {} · {}", step.label, step.note)),
        _ => Action::Status(format!("{id}: {}", step.label)),
    }
}

/// `Enter` on the line `past` of the open history.
fn activate_past(snap: &Snapshot, id: &IssueId, past: Past, state: &mut State) -> Action {
    let history = history_of(snap, id);
    match past {
        Past::Run(r) => {
            state.validation = (state.validation != Some(r)).then_some(r);
            Action::None
        }
        Past::Gate(r, g) => match history.iter().find(|v| v.id == r) {
            Some(v) if g < v.gates.len() => window(v.id, id, &v.finished_at, gate_section(&v.gates[g])),
            _ => Action::None,
        },
    }
}

/// One level back in the history: the open validation, else the history itself.
fn leave_history(state: &mut State) {
    match state.validation.take() {
        Some(r) => state.past = Some(Past::Run(r)),
        None => state.fold(),
    }
}

/// The output of a verification row for `o`: the run in flight, else every gate of the recorded one.
fn verification_output(v: &Verification) -> Action {
    let id = &v.run.issue_id;
    match v.last {
        _ if v.phase == Phase::Running => Action::OpenGate(id.clone()),
        Some(last) if !last.gates.is_empty() => {
            let body: Vec<String> = last.gates.iter().map(gate_section).collect();
            window(last.id, id, &last.finished_at, body.join("\n"))
        }
        _ => Action::Status(format!("{id} has no gate output yet")),
    }
}

/// `Enter` on gate step `i` of an open verification row.
fn activate_verification(snap: &Snapshot, v: &Verification, i: usize) -> Action {
    let id = &v.run.issue_id;
    let steps = verification_steps(snap, id, v.last);
    let Some(step) = steps.get(i) else {
        return Action::None;
    };
    let StepKind::Gate(name) = &step.kind else {
        return Action::None;
    };
    if step.mark == StepMark::Running {
        return Action::OpenGate(id.clone());
    }
    if step.mark == StepMark::Skipped {
        // while the gates run, the recorded verification is an earlier one
        let running = snap
            .gate_live
            .as_ref()
            .is_some_and(|l| l.kind == "verify" && &l.issue == id);
        let recorded = v.last.filter(|_| !running).and_then(|l| {
            Some((
                l,
                l.gates.iter().find(|g| &g.name == name && g.skipped.is_some())?,
            ))
        });
        return match recorded {
            Some((last, g)) => window(last.id, id, &last.finished_at, gate_section(g)),
            None => Action::Status(skipped_text(id, name)),
        };
    }
    if let Some(last) = v.last {
        if let Some(g) = last.gates.iter().find(|g| &g.name == name) {
            return window(last.id, id, &last.finished_at, gate_section(g));
        }
    }
    let live = snap.gate_live.as_ref().filter(|l| &l.issue == id);
    match live.and_then(|l| l.finished.iter().find(|g| &g.name == name)) {
        Some(g) => window(0, id, &snap.now, format!("gate {name}\n{}", g.tail.trim_end())),
        None => Action::Status(format!("{id}: no output kept for gate {name}")),
    }
}

/// How many lines the cursor can walk under the selected row.
fn walkable(snap: &Snapshot, row: &Row, state: &State) -> usize {
    match row {
        _ if !state.expanded => 0,
        Row::Item(item) => cursor_lines(&item_steps(snap, item)).len(),
        Row::Verify(v) => verification_steps(snap, &v.run.issue_id, v.last).len(),
        Row::Merged(_) => 0,
    }
}

/// Keys of the Queue view: navigation (j/k walk the lines of the open row before they leave it), `l`/`h`
/// open and fold, `Enter` acts on the line the cursor is on, `H` the validations, `Esc` one level back,
/// `r` retry, `v` verify, `o` the gate output, `f` the reviewer.
pub fn handle_key(key: KeyEvent, snap: &Snapshot, state: &mut State) -> Action {
    let rows = list(snap);
    let sel = selected(snap, state);
    if let Some(row) = rows.get(sel).filter(|_| state.history) {
        let lines = past_lines(history_of(snap, row.issue()), state.validation);
        let at = state.past.and_then(|p| lines.iter().position(|l| *l == p));
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                if let Some(next) = lines.get(at.map_or(0, |c| c + 1)) {
                    state.past = Some(*next);
                    return Action::None;
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if let Some(c) = at {
                    state.past = c.checked_sub(1).map(|c| lines[c]);
                    return Action::None;
                }
            }
            _ => {}
        }
    } else if let Some(row) = rows.get(sel) {
        let lines = walkable(snap, row, state);
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                let next = state.cursor.map_or(0, |c| c + 1);
                if next < lines {
                    state.cursor = Some(next);
                    return Action::None;
                }
            }
            KeyCode::Char('k') | KeyCode::Up => match state.cursor {
                Some(0) => {
                    state.cursor = None;
                    return Action::None;
                }
                Some(c) if lines > 0 => {
                    state.cursor = Some(c.min(lines) - 1);
                    return Action::None;
                }
                _ => {}
            },
            _ => {}
        }
    }
    if let Some(i) = move_selection(&key, sel, rows.len()) {
        state.select(i);
        return Action::None;
    }
    state.selected = sel;
    let Some(row) = rows.get(sel).copied() else {
        return Action::None;
    };
    let id = row.issue().clone();
    let past = |state: &State| {
        state
            .past
            .filter(|p| past_lines(history_of(snap, &id), state.validation).contains(p))
    };
    match key.code {
        KeyCode::Char('H') => {
            let open = !state.history;
            state.fold();
            state.history = open;
            Action::None
        }
        KeyCode::Esc => {
            if state.history {
                leave_history(state);
            } else {
                state.fold();
            }
            Action::None
        }
        KeyCode::Char('h') | KeyCode::Left if state.history => {
            leave_history(state);
            Action::None
        }
        KeyCode::Char('l') | KeyCode::Right if state.history => match past(state) {
            Some(p @ Past::Run(r)) if state.validation != Some(r) => activate_past(snap, &id, p, state),
            _ => Action::None,
        },
        KeyCode::Enter if state.history => match past(state) {
            Some(p) => activate_past(snap, &id, p, state),
            None => {
                state.fold();
                Action::None
            }
        },
        KeyCode::Char('l') | KeyCode::Right if !matches!(row, Row::Merged(_)) => {
            state.expanded = true;
            Action::None
        }
        KeyCode::Char('h') | KeyCode::Left => {
            if state.cursor.is_some() {
                state.cursor = None;
            } else {
                state.expanded = false;
            }
            Action::None
        }
        KeyCode::Enter => match row {
            // a merged task has no steps left to walk: what it has is its history
            Row::Merged(_) => {
                state.history = true;
                Action::None
            }
            _ if !state.expanded => {
                state.expanded = true;
                Action::None
            }
            _ if state.cursor.is_none() => {
                state.expanded = false;
                Action::None
            }
            Row::Verify(v) => activate_verification(snap, &v, state.cursor.unwrap_or(0)),
            Row::Item(item) => {
                let c = state.cursor.unwrap_or(0);
                let steps = item_steps(snap, item);
                match cursor_lines(&steps).get(c) {
                    Some(Cursor::Attempt(n)) => {
                        match state.opened.iter().position(|o| o == n) {
                            Some(at) => {
                                state.opened.remove(at);
                            }
                            None => state.opened.push(*n),
                        }
                        Action::None
                    }
                    Some(Cursor::Step(i)) => activate_step(snap, item, &steps.steps[*i]),
                    None => Action::None,
                }
            }
        },
        KeyCode::Char(c @ ('o' | 'r' | 'v' | 'f' | 'e')) => act(snap, row, c),
        _ => Action::None,
    }
}

/// The action keys on a row.
fn act(snap: &Snapshot, row: Row, key: char) -> Action {
    let id = row.issue().clone();
    let reviewer = || {
        let found = snap
            .review_of
            .iter()
            .find(|(rid, link)| link.reviews == id && snap.run_for(rid).is_some())
            .map(|(rid, _)| rid.clone());
        match found {
            Some(rid) => Action::Focus(rid),
            None => Action::Status(format!("{id} has no reviewer running")),
        }
    };
    match (key, row) {
        ('f', _) => reviewer(),
        ('e', Row::Item(item)) if matches!(next_step(snap, item), Some(Next::Spent(_))) => {
            snap.extra_round_action(&id)
        }
        ('e', _) => Action::Status(format!(
            "{id}: e gives an extra round when the review rounds are used up and the last verdict is changes"
        )),
        ('o', Row::Verify(v)) => verification_output(&v),
        ('r', Row::Verify(_)) => {
            Action::Status(format!("{id}: not in the merge queue yet, nothing to retry"))
        }
        ('v', Row::Verify(v)) if v.phase == Phase::Failed => Action::Verify(id),
        ('v', Row::Verify(v)) => Action::Status(match v.phase {
            Phase::SentBack => format!("{id}: the worker is fixing it; nothing to verify yet"),
            _ => format!("{id}: the verification is on its way"),
        }),
        ('o', Row::Item(item) | Row::Merged(item)) => {
            let body = gate_output(snap, item);
            if body.is_empty() {
                Action::Status(format!("{id} has no gate output yet"))
            } else {
                open_text(item, body)
            }
        }
        ('r' | 'v', Row::Merged(_)) => Action::Status(format!("{id}: it is merged")),
        ('r' | 'v', Row::Item(item)) if matches!(next_step(snap, item), Some(Next::Verifying)) => {
            Action::Status(format!("{id}: the verification is on its way"))
        }
        ('r' | 'v', Row::Item(item)) if matches!(next_step(snap, item), Some(Next::Fixing)) => {
            Action::Status(format!("{id}: the worker is fixing it; nothing to do"))
        }
        ('r', Row::Item(item)) if needs_a_fix(item) => match next_step(snap, item) {
            Some(Next::Spent(step)) => Action::Status(format!("{id}: {step}")),
            _ => Action::Retry(id),
        },
        ('r' | 'v', Row::Item(item)) if snap.parked_files(item).is_some() => {
            Action::Status(format!("{id}: approved; {PARKED_ADVICE}"))
        }
        ('r', Row::Item(item)) => Action::Status(format!(
            "{id}: r retries a failed or blocked merge; it is {}",
            item.state
        )),
        ('v', Row::Item(item)) if needs_a_fix(item) => Action::Verify(id),
        ('v', Row::Item(item)) => Action::Status(format!(
            "{id}: v verifies the run of a failed or blocked merge; it is {}",
            item.state
        )),
        _ => Action::None,
    }
}
