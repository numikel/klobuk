//! The Now view: the operator's desk. It answers "does the factory need something from me, and if
//! not, what is it doing" with four borderless sections: NEEDS YOU, RUNNING, UP NEXT, DONE TODAY.
//!
//! The row model (`running`, `up_next`, `done_today`, and the NEEDS YOU list the snapshot carries) is a
//! pure function of a [`Snapshot`], so the key handling walks the same rows the renderer draws.

use std::collections::{BTreeMap, BTreeSet};

use klobuk_core::config::NotifyCfg;
use klobuk_core::remind::{due, workers_waiting, WaitKind, Waiting};
use klobuk_core::*;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use time::OffsetDateTime;

use klobuk_store::serve_pulse::{self, LoopState};

use super::steps::run_gate_text;
use crate::commands::repo::{
    all_changes_commands, blocked_merge, listed, listed_first, BlockedMerge, Blocks, Uncommitted,
};
use crate::keep_awake::CHARGER_WAIT;
use crate::tui::app::{Action, View};
use crate::tui::bindings::*;
use crate::tui::overlays::InputTarget;
use crate::tui::snapshot::{
    age, answer_question, first_line, fit, money, move_selection, offset_of, parse_time, span_of,
    stopped_reply_input, text_width, trunc, wrap_text, LoopInfo, Need, NeedSource, PlanView, Snapshot,
    PARKED_ADVICE,
};
use crate::tui::theme::{Mark, Theme};

/// How many up-next ids the one-line summary names.
const UP_NEXT_IDS: usize = 3;

/// The Config row that holds `[notify] after_minutes`, the wait after which a row is overdue.
const AFTER_MINUTES_KEY: &str = "notify.after_minutes";

/// Shown before the age of an overdue NEEDS YOU row, so the mark never depends on colour alone.
const OVERDUE_MARK: &str = "!";

/// Width of the age cell of a NEEDS YOU row: the mark or two blanks, then the age (at most `59 min`),
/// and a gap before the key.
const AGE_W: usize = 10;

/// Width of the step name in a PLANNING row, and of the time next to it.
const STEP_W: usize = 22;
const STEP_TIME_W: usize = 21;

/// Width of the state cell of a RUNNING row: room for `fixing after review`.
const RUN_STATE_W: usize = 19;

/// How many uncommitted files, and how many tasks they block, the warning names.
const SHOWN: usize = 3;

/// The column the commands of that warning start in.
const COMMAND_X: usize = 7;

/// Selection over the NEEDS YOU rows followed by the RUNNING rows.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub selected: usize,
}

/// One RUNNING row.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRow {
    pub issue: IssueId,
    pub reviewer: bool,
    /// The run state, or `review` for a reviewer.
    pub state: String,
    /// The issue title, or `<reviewed id> · <model> · round N` for a reviewer.
    pub title: String,
    pub cost: f64,
    pub budget: Option<f64>,
    pub since: String,
    /// What a run that waits for the gate slot or runs its gates says about it (`Enter` opens the live
    /// output of the gate in flight); `None` for any other run.
    pub gate: Option<String>,
}

/// The row the Now view's selection points at.
#[derive(Debug, Clone, PartialEq)]
pub enum NowRow {
    /// The loop is not running (first NEEDS YOU row; `Enter` explains it).
    Loop,
    Need(Need),
    Running(RunRow),
}

impl NowRow {
    /// The issue of the row; the loop row has none.
    pub fn issue(&self) -> Option<&IssueId> {
        match self {
            NowRow::Loop => None,
            NowRow::Need(n) => Some(&n.issue),
            NowRow::Running(r) => Some(&r.issue),
        }
    }

    /// What the row is called in a message: its issue, or `loop`.
    fn name(&self) -> String {
        self.issue()
            .map_or_else(|| "loop".to_string(), ToString::to_string)
    }

    /// What to say after a key that does not fit the row.
    pub fn advice(&self) -> String {
        match self {
            NowRow::Loop => "Enter explains why the loop is not running, S starts it".to_string(),
            NowRow::Need(n) if n.is_parked() => PARKED_ADVICE.to_string(),
            NowRow::Need(n) => format!("this row takes {}", n.act.hint()),
            NowRow::Running(_) => "it is running".to_string(),
        }
    }
}

pub const BINDINGS: &[Binding] = &[
    b(
        "j / k",
        "move",
        HELP_MOVE,
        Group::Everywhere,
        NOW,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "a",
        "answer",
        HELP_ANSWER,
        Group::NeedsYou,
        NOW,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "f",
        "focus pane",
        HELP_FOCUS,
        Group::NeedsYou,
        NOW,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "Enter",
        "open issue",
        HELP_OPEN,
        Group::Everywhere,
        NOW,
        NORMAL,
        Slot::Hint,
    ),
    b(
        "v",
        "verify",
        HELP_VERIFY,
        Group::NeedsYou,
        NOW,
        NORMAL,
        Slot::None,
    ),
    b("x", "abort", HELP_ABORT, Group::NeedsYou, NOW, NORMAL, Slot::None),
    b(
        "b",
        "budget",
        "set a new budget; an over-budget run\nresumes unless the tool cap stopped it",
        Group::NeedsYou,
        NOW,
        NORMAL,
        Slot::None,
    ),
    // Listed under NEEDS YOU, where it works: on a merge row of this view. The Queue view's own `r`
    // sends a message (QUEUE gets this key from the Queue task, when that view retries).
    b(
        "r",
        "retry",
        "Now, on a merge row: try it again\nafter a fix",
        Group::NeedsYou,
        NOW,
        NORMAL,
        Slot::None,
    ),
    b(
        "e",
        "extra round",
        HELP_EXTRA_ROUND,
        Group::NeedsYou,
        NOW,
        NORMAL,
        Slot::None,
    ),
];

const NOW: &[View] = &[View::Now];

/// `fixing after review` / `fixing after gate`: what a working run is doing when its issue still has a
/// failed merge item, i.e. a reviewer or a post-rebase gate sent the worker back (the item stays
/// `failed` until the worker finishes again). The text of the item's error tells which of the two.
fn fixing_label(snap: &Snapshot, issue: &IssueId) -> Option<&'static str> {
    let item = snap
        .queue
        .iter()
        .find(|m| &m.issue_id == issue && m.state == MergeState::Failed)?;
    let error = first_line(item.last_error.as_deref()?)?;
    if error.starts_with("review asks for changes") {
        Some("fixing after review")
    } else if error.starts_with("gate `") {
        Some("fixing after gate")
    } else {
        None
    }
}

/// Active runs that are not already a NEEDS YOU row (a blocked, stalled or over-budget run is listed
/// there, once), including reviewer runs, oldest first. A worker fixing what a reviewer or a gate
/// found says so (`fixing after review`), which is why its failed merge item is not in NEEDS YOU.
pub fn running(snap: &Snapshot) -> Vec<RunRow> {
    snap.runs
        .iter()
        .filter(|r| {
            matches!(
                r.state,
                RunState::Starting | RunState::Working | RunState::Finishing | RunState::Verifying
            )
        })
        .map(|r| {
            let issue = snap.issue(&r.issue_id);
            let reviewer = issue.is_some_and(|i| i.kind == IssueType::Review);
            let mut title = if reviewer {
                snap.reviewer_text(&r.issue_id)
            } else {
                String::new()
            };
            if title.is_empty() {
                title = issue.map(|i| i.title.clone()).unwrap_or_default();
            }
            RunRow {
                issue: r.issue_id.clone(),
                reviewer,
                state: if r.state == RunState::Working && snap.restarted.contains(&r.issue_id) {
                    "restarted".into()
                } else if reviewer {
                    "review".into()
                } else if let Some(fixing) =
                    fixing_label(snap, &r.issue_id).filter(|_| r.state == RunState::Working)
                {
                    fixing.into()
                } else {
                    r.state.to_string()
                },
                title,
                cost: r.cost_usd,
                budget: r.budget_usd,
                since: r.started_at.clone(),
                gate: run_gate_text(snap, r),
            }
        })
        .collect()
}

/// The UP NEXT line: how many `ready` + `backlog` tasks there are, the first few ids and, when they
/// all wait for the same single issue, which one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpNext {
    pub count: usize,
    pub ids: Vec<IssueId>,
    pub waits_for: Option<IssueId>,
}

pub fn up_next(snap: &Snapshot) -> UpNext {
    let mut items: Vec<&Issue> = snap
        .issues
        .iter()
        .filter(|i| i.kind == IssueType::Task && matches!(i.status, Status::Ready | Status::Backlog))
        .collect();
    // ready before backlog, then by id
    items.sort_by(|a, b| (a.status != Status::Ready, &a.id).cmp(&(b.status != Status::Ready, &b.id)));
    let unmet = |id: &IssueId| -> BTreeSet<IssueId> {
        snap.deps
            .iter()
            .filter(|d| &d.issue_id == id)
            .filter(|d| {
                snap.issues
                    .iter()
                    .any(|i| i.id == d.depends_on && !i.status.is_terminal())
            })
            .map(|d| d.depends_on.clone())
            .collect()
    };
    let mut shared: Option<BTreeSet<IssueId>> = None;
    for i in &items {
        let mine = unmet(&i.id);
        shared = Some(match shared {
            None => mine,
            Some(s) => s.intersection(&mine).cloned().collect(),
        });
    }
    let waits_for = shared.filter(|s| s.len() == 1).and_then(|s| s.into_iter().next());
    UpNext {
        count: items.len(),
        ids: items.iter().take(UP_NEXT_IDS).map(|i| i.id.clone()).collect(),
        waits_for,
    }
}

/// Issues closed today (local date of the snapshot), newest first. Review issues are internal and left out.
pub fn done_today(snap: &Snapshot) -> Vec<IssueId> {
    let offset = offset_of(snap);
    let Some(today) = parse_time(&snap.now).map(|t: OffsetDateTime| t.to_offset(offset).date()) else {
        return Vec::new();
    };
    let mut closed: Vec<(&str, &IssueId)> = snap
        .issues
        .iter()
        .filter(|i| i.status == Status::Done && i.kind != IssueType::Review)
        .filter_map(|i| {
            let at = i.closed_at.as_deref()?;
            (parse_time(at)?.to_offset(offset).date() == today).then_some((at, &i.id))
        })
        .collect();
    closed.sort_by(|a, b| b.cmp(a));
    closed.into_iter().map(|(_, id)| id.clone()).collect()
}

/// 1 when the loop is not running (its row leads NEEDS YOU), else 0.
fn loop_rows(snap: &Snapshot) -> usize {
    usize::from(snap.loop_notice().is_some())
}

/// Number of selectable rows: the loop row, NEEDS YOU, then RUNNING.
pub fn rows(snap: &Snapshot) -> usize {
    loop_rows(snap) + snap.needs_you.len() + running(snap).len()
}

/// The selection, kept inside the rows.
pub fn selected(snap: &Snapshot, state: &State) -> usize {
    state.selected.min(rows(snap).saturating_sub(1))
}

/// What the selection points at: the NEEDS YOU rows first, then the RUNNING rows.
pub fn selected_row(snap: &Snapshot, state: &State) -> Option<NowRow> {
    let i = selected(snap, state);
    let lead = loop_rows(snap);
    let n = lead + snap.needs_you.len();
    if i < lead {
        Some(NowRow::Loop)
    } else if i < n {
        snap.needs_you.get(i - lead).cloned().map(NowRow::Need)
    } else {
        running(snap).into_iter().nth(i - n).map(NowRow::Running)
    }
}

/// `[notify] after_minutes` as the snapshot's Config rows hold it (`0` = reminders, and so the marks,
/// are off). A snapshot without that row has the default; a value that does not parse marks nothing.
fn after_minutes(snap: &Snapshot) -> u64 {
    match snap.config.iter().find(|r| r.key == AFTER_MINUTES_KEY) {
        None => NotifyCfg::default().after_minutes,
        Some(row) => row.raw.trim().parse().unwrap_or(0),
    }
}

/// What `need` waits on, in the words of the reminder rules.
fn wait_kind(source: &NeedSource) -> WaitKind {
    match source {
        NeedSource::BlockedRun => WaitKind::RunBlocked,
        NeedSource::Question(_) => WaitKind::Question,
        NeedSource::Reply(_) => WaitKind::RunBlocked,
        NeedSource::Permission(_) => WaitKind::Permission,
        NeedSource::Run(RunState::Failed) => WaitKind::RunFailed,
        NeedSource::Run(RunState::Stalled) => WaitKind::RunStalled,
        NeedSource::Run(_) => WaitKind::RunOverBudget,
        NeedSource::Merge(MergeState::Failed) => WaitKind::MergeFailed,
        NeedSource::Merge(_) => WaitKind::MergeBlocked,
    }
}

/// Whether `need` has waited at least `[notify] after_minutes`. It asks [`due`] with nothing reminded
/// yet, so the threshold is the one `klobuk serve` applies when it sends the first reminder.
pub fn is_overdue(snap: &Snapshot, need: &Need) -> bool {
    let Some(now) = parse_time(&snap.now) else {
        return false;
    };
    let cfg = NotifyCfg {
        after_minutes: after_minutes(snap),
        ..NotifyCfg::default()
    };
    let waiting = [Waiting {
        issue: need.issue.clone(),
        kind: wait_kind(&need.source),
        since: need.since.clone(),
        reason: String::new(),
        key: String::new(),
    }];
    !due(&waiting, &BTreeMap::new(), &BTreeMap::new(), now, &cfg).is_empty()
}

/// Where the loop runs, in which mode, and the keys that act on it; `None` when no pulse was written.
fn loop_line(info: &LoopInfo) -> Option<String> {
    let pid = info.pid?;
    let place = info.pane_id.as_ref().map(|p| format!("Herdr pane {p}"));
    let focus = place.as_ref().map(|_| "L focus");
    let mode = info.mode.as_str();
    let parts: Vec<String> = if !info.state.is_running() {
        let ran = match &place {
            Some(place) => format!("it ran {mode} in {place}"),
            None => format!("it ran {mode} in a terminal outside Herdr"),
        };
        // the reason first: a narrow terminal cuts the end of the line, and the NEEDS YOU row before it
        let what = match &info.state {
            LoopState::Stopped {
                reason: Some(reason), ..
            } => format!("stopped: {reason}"),
            _ => "stopped".to_string(),
        };
        [
            Some(what),
            Some(ran),
            focus.map(Into::into),
            Some("S start".into()),
        ]
        .into_iter()
        .flatten()
        .collect()
    } else {
        let what = match &info.stopping {
            Some(reason) => format!("stopping: {reason}"),
            None => match info.state.pause_line() {
                Some(line) if line.starts_with(CHARGER_WAIT) => format!("{mode}, {CHARGER_WAIT}"),
                Some(_) => format!("{mode}, paused for usage limits"),
                None => mode.to_string(),
            },
        };
        let place = place
            .clone()
            .unwrap_or_else(|| format!("a terminal outside Herdr (pid {pid})"));
        let stop = info.stopping.is_none().then_some("X stop");
        [
            Some(what),
            Some(place),
            focus.map(Into::into),
            stop.map(Into::into),
        ]
        .into_iter()
        .flatten()
        .collect()
    };
    Some(parts.join(" · "))
}

/// The tasks that run or wait in the merge queue and whose file scope holds one of the files.
fn heading_for_a_block(snap: &Snapshot, found: &Uncommitted) -> Vec<BlockedMerge> {
    let active: BTreeSet<&IssueId> = snap
        .runs
        .iter()
        .map(|r| &r.issue_id)
        .chain(snap.queue.iter().map(|m| &m.issue_id))
        .collect();
    active
        .into_iter()
        .filter_map(|id| snap.issue(id))
        .filter(|i| i.kind != IssueType::Review)
        .filter_map(|i| blocked_merge(Some(found), i))
        .collect()
}

/// The warning about uncommitted files, the tasks it will block and the commands that commit them. The
/// block has nothing to select, so the view cannot scroll past it: it names [`SHOWN`] files and tasks.
/// A command is copied from the screen, so it is never wrapped: with more files than that, or a command
/// wider than its line, the block gives the commands that take every change.
fn uncommitted_lines(
    found: &Uncommitted,
    blocked: &[BlockedMerge],
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let which = if found.files.len() == 1 { "it" } else { "them" };
    let count = found.files.len();
    // a long list is one line with the count first, so the cut takes names and never the count
    let head = if count > SHOWN {
        let head = format!("uncommitted: {count} files: {}", listed(&found.files[..SHOWN]));
        trunc(&head, width.saturating_sub(6))
    } else {
        format!("uncommitted: {}", listed(&found.files))
    };
    let fits = found
        .commands
        .iter()
        .all(|c| text_width(c) <= width.saturating_sub(COMMAND_X + 1));
    let commands = if count <= SHOWN && fits {
        found.commands.clone()
    } else {
        all_changes_commands()
    };
    let why = match found.blocks() {
        Blocks::Everything => {
            let until = if count == 1 { "it is" } else { "they are" };
            format!("no branch will be merged until {until} committed; in the repository root:")
        }
        Blocks::Merge => {
            format!("a branch that changes {which} will not be merged; commit in the repository root:")
        }
        Blocks::Pull => {
            format!("main cannot pull a merged branch that changes {which}; commit in the repository root:")
        }
    };
    let mut lines = Vec::new();
    for (i, part) in wrap_text(&head, width.saturating_sub(6)).into_iter().enumerate() {
        let lead = if i == 0 {
            Span::styled(format!("   {} ", Mark::Needs.glyph()), theme.mark(Mark::Needs))
        } else {
            Span::raw("     ")
        };
        lines.push(Line::from(vec![lead, Span::styled(part, theme.warn())]));
    }
    let mut push = |indent: usize, text: &str| {
        for part in wrap_text(text, width.saturating_sub(indent + 1)) {
            lines.push(Line::raw(format!("{}{part}", " ".repeat(indent))));
        }
    };
    push(5, &why);
    // one line a task, cut at the edge: the task and its file lead the sentence
    for b in blocked.iter().take(SHOWN) {
        let message = found.blocked_message(&b.issue, &listed_first(&b.files, 1));
        push(5, &trunc(&message, width.saturating_sub(6)));
    }
    if blocked.len() > SHOWN {
        push(5, &format!("+{} more tasks", blocked.len() - SHOWN));
    }
    for command in &commands {
        push(COMMAND_X, command);
    }
    lines
}

fn title(text: String, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(format!(" {text}"), theme.bold()))
}

/// Whether `need` is a failed or blocked merge that a retry would refuse.
fn spent(snap: &Snapshot, need: &Need) -> bool {
    matches!(need.source, NeedSource::Merge(_)) && !need.is_parked() && snap.rounds_spent(&need.issue)
}

/// What the end of a NEEDS YOU row offers, and the line under a row that no single key settles.
fn row_step(snap: &Snapshot, need: &Need) -> (String, Option<String>) {
    if need.is_parked() {
        let step = format!("{PARKED_ADVICE}; the next tick goes on with the merge");
        ("Enter open".into(), Some(step))
    } else if spent(snap, need) {
        let hint = if snap.offers_extra_round(&need.issue) {
            "e extra round"
        } else {
            "raise limit"
        };
        (hint.into(), Some(snap.rounds_step(&need.issue)))
    } else {
        (need.act.hint(), None)
    }
}

/// How long a plan that failed or was cut off stays listed when no newer plan starts.
const PLAN_KEPT_SECS: u64 = 24 * 60 * 60;

/// The planning runs the view lists: those that still run, and those that failed or were cut off
/// until a newer plan starts, for [`PLAN_KEPT_SECS`] at most.
fn shown_plans(snap: &Snapshot) -> Vec<&PlanView> {
    let superseded = |p: &PlanView| {
        snap.plans
            .iter()
            .any(|o| o.run.id != p.run.id && o.run.started_at > p.run.last_at)
    };
    snap.plans
        .iter()
        .filter(|p| match &p.run.end {
            Some((_, PlanEnd::Finished { .. })) => false,
            None if !p.cut_off => true,
            _ => !superseded(p) && seconds_since(snap, &p.run.last_at) < PLAN_KEPT_SECS,
        })
        .collect()
}

/// Why `plan` stopped and the command that helps; `None` while it runs.
fn trouble(plan: &PlanView) -> Option<(&str, &str)> {
    match &plan.run.end {
        Some((_, PlanEnd::Failed { reason, command })) => Some((reason, command)),
        None if plan.cut_off => Some((
            "the plan was cut off: its process ended",
            "klobuk plan new --from <idea file>",
        )),
        _ => None,
    }
}

/// Seconds from `then` to the time of the snapshot.
fn seconds_since(snap: &Snapshot, then: &str) -> u64 {
    match (parse_time(&snap.now), parse_time(then)) {
        (Some(now), Some(then)) => u64::try_from((now - then).whole_seconds()).unwrap_or(0),
        _ => 0,
    }
}

/// PLANNING: each run of `klobuk plan new` with its steps, marked `[x]` done, `[ ]` running or
/// waiting and `[!]` failed, in plain ASCII. A plan is no issue, so no row here can be selected.
fn planning_lines(snap: &Snapshot, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let plans = shown_plans(snap);
    if plans.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![title(format!("PLANNING ({})", plans.len()), theme)];
    for plan in plans {
        let run = &plan.run;
        let dry = if run.dry_run { " · dry run, no issues" } else { "" };
        let head = format!("plan started {} ago{dry}", age(&snap.now, &run.started_at));
        lines.push(Line::raw(format!("   {head}")));
        let of = run.steps.len();
        for (i, step) in run.steps.iter().enumerate() {
            let cost = |c: &Option<f64>| c.map(|c| format!("${c:.3}")).unwrap_or_default();
            let (mark, time, cost, style) = match &step.state {
                PlanStepState::Waiting => ("[ ]", "waiting".to_string(), String::new(), theme.dim()),
                PlanStepState::Running(_) if plan.cut_off => {
                    ("[!]", "cut off".to_string(), String::new(), theme.warn())
                }
                PlanStepState::Running(since) => (
                    "[ ]",
                    format!("running {}", span_of(seconds_since(snap, since))),
                    String::new(),
                    Style::default(),
                ),
                PlanStepState::Done { seconds, cost_usd } => {
                    ("[x]", span_of(*seconds), cost(cost_usd), Style::default())
                }
                PlanStepState::Failed { seconds, cost_usd } => (
                    "[!]",
                    format!("failed, {}", span_of(*seconds)),
                    cost(cost_usd),
                    theme.warn(),
                ),
            };
            let name = format!("{}/{of} {}", i + 1, step.name);
            let row = format!(
                "     {mark} {}  {}  {cost}",
                fit(&name, STEP_W),
                fit(&time, STEP_TIME_W)
            );
            lines.push(Line::styled(trunc(row.trim_end(), width), style));
        }
        if let Some((reason, command)) = trouble(plan) {
            for (i, part) in wrap_text(reason, width.saturating_sub(10))
                .into_iter()
                .enumerate()
            {
                let lead = if i == 0 { "[!] " } else { "    " };
                lines.push(Line::styled(format!("     {lead}{part}"), theme.warn()));
            }
            lines.push(Line::raw(format!("         {command}")));
        }
    }
    lines.push(Line::raw(""));
    lines
}

/// Draws the four sections into `area`, one cell in from the left.
pub fn render(frame: &mut Frame, area: Rect, snap: &Snapshot, state: &State, theme: &Theme) {
    let width = area.width as usize;
    let needs = &snap.needs_you;
    let notice = snap.loop_notice();
    let lead = usize::from(notice.is_some());
    let running = running(snap);
    let selected = selected(snap, state);
    let id_w = needs
        .iter()
        .map(|n| &n.issue)
        .chain(running.iter().map(|r| &r.issue))
        .map(|id| id.as_str().chars().count())
        .max()
        .unwrap_or(0)
        .max(6);
    let select_marker = |i: usize| if i == selected { "▸ " } else { "  " };
    let row_style = |i: usize| {
        if i == selected {
            theme.selected()
        } else {
            Style::default()
        }
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut selected_line = 0;
    if let Some(line) = snap.serve.as_ref().and_then(loop_line) {
        lines.push(Line::from(vec![
            Span::styled(" LOOP  ", theme.bold()),
            Span::styled(trunc(&line, width.saturating_sub(7)), theme.dim()),
        ]));
    }
    // fixed columns: margin 1, selector 2, mark 2, id, gap 2, label 15, gap 2, age 10, key 13 (`Enter explain`)
    let text_w = width
        .saturating_sub(1 + 2 + 2 + id_w + 2 + 15 + 2 + AGE_W + 13)
        .max(8);

    // While work runs or waits, an uncommitted file is something to resolve now, before a merge; with
    // nothing to block it is only said above the list.
    let pending = snap.work_pending();
    let uncommitted = snap.uncommitted.as_ref();
    let to_resolve = uncommitted.filter(|_| pending);
    let warning = |found| uncommitted_lines(found, &heading_for_a_block(snap, found), width, theme);
    if let Some(found) = uncommitted.filter(|_| !pending) {
        lines.extend(warning(found));
    }
    let count = lead + needs.len() + usize::from(to_resolve.is_some());
    lines.push(title(format!("NEEDS YOU ({count})"), theme));
    if count == 0 {
        lines.push(Line::from(Span::styled("   Nothing needs you.", theme.dim())));
    }
    if let Some(notice) = &notice {
        if selected == 0 {
            selected_line = lines.len();
        }
        let waited = match snap.serve.as_ref().map(|i| &i.state) {
            Some(LoopState::Stopped { age_s, .. }) => serve_pulse::fmt_age(*age_s),
            _ => "-".to_string(),
        };
        lines.push(
            Line::from(vec![
                Span::raw(format!(" {}", select_marker(0))),
                Span::styled(format!("{} ", Mark::Needs.glyph()), theme.mark(Mark::Needs)),
                Span::styled(format!("{}  ", fit("loop", id_w)), theme.bold()),
                Span::raw(fit(if waited == "-" { "not running" } else { "stopped" }, 15)),
                Span::styled(format!("{}  ", fit(notice, text_w)), theme.warn()),
                Span::raw(fit(&format!("  {waited}"), AGE_W)),
                Span::styled("Enter explain", theme.key()),
            ])
            .style(row_style(0)),
        );
    }
    if let Some(found) = to_resolve {
        lines.extend(warning(found));
    }
    for (j, n) in needs.iter().enumerate() {
        let i = lead + j;
        if i == selected {
            selected_line = lines.len();
        }
        let mark = Mark::Needs;
        // an overdue row prefixes its age with `!` in the attention style (the banner's); the other
        // rows get blanks of the same width, so the ages line up
        let (waited, waited_style) = if is_overdue(snap, n) {
            (
                format!("{OVERDUE_MARK} {}", age(&snap.now, &n.since)),
                theme.warn(),
            )
        } else {
            (format!("  {}", age(&snap.now, &n.since)), Style::default())
        };
        // a review issue names what it reviews; the text of the row gives up the columns
        let name = snap.id_label(&n.issue);
        let name_w = id_w.max(text_width(&name));
        let (hint, step) = row_step(snap, n);
        lines.push(
            Line::from(vec![
                Span::raw(format!(" {}", select_marker(i))),
                Span::styled(format!("{} ", mark.glyph()), theme.mark(mark)),
                Span::styled(format!("{}  ", fit(&name, name_w)), theme.bold()),
                Span::raw(fit(&n.label, 15)),
                Span::raw(format!(
                    "{}  ",
                    fit(&n.text, text_w.saturating_sub(name_w - id_w).max(8))
                )),
                Span::styled(fit(&waited, AGE_W), waited_style),
                Span::styled(hint, theme.key()),
            ])
            .style(row_style(i)),
        );
        if let Some(step) = step {
            let indent = 1 + 2 + 2 + id_w + 2;
            let step = format!("you must act: {step}");
            lines.push(Line::from(vec![
                Span::raw(" ".repeat(indent)),
                Span::styled(trunc(&step, width.saturating_sub(indent).max(8)), theme.warn()),
            ]));
        }
    }
    lines.push(Line::raw(""));
    lines.extend(planning_lines(snap, width, theme));

    lines.push(title(format!("RUNNING ({})", running.len()), theme));
    if running.is_empty() {
        lines.push(Line::from(Span::styled(
            "   No worker is running. Press Tab for the Board to start one.",
            theme.dim(),
        )));
    }
    // fixed columns: margin 1, selector 2, mark 2, id, gap 2, state 19, gap 2, money 14, gap 2, elapsed 8
    let title_w = width
        .saturating_sub(1 + 2 + 2 + id_w + 2 + RUN_STATE_W + 2 + 14 + 2 + 8)
        .max(8);
    for (j, r) in running.iter().enumerate() {
        let i = lead + needs.len() + j;
        if i == selected {
            selected_line = lines.len();
        }
        let mark = if r.reviewer { Mark::Review } else { Mark::Working };
        lines.push(
            Line::from(vec![
                Span::raw(format!(" {}", select_marker(i))),
                Span::styled(format!("{} ", mark.glyph()), theme.mark(mark)),
                Span::styled(format!("{}  ", fit(r.issue.as_str(), id_w)), theme.bold()),
                Span::raw(format!("{}  ", fit(&r.state, RUN_STATE_W))),
                Span::raw(format!("{}  ", fit(&r.title, title_w))),
                Span::raw(format!("{}  ", fit(&money(r.cost, r.budget), 14))),
                Span::raw(age(&snap.now, &r.since)),
            ])
            .style(row_style(i)),
        );
        // what the run waits for or runs, under its row, in the column of the title
        if let Some(gate) = &r.gate {
            let indent = 1 + 2 + 2 + id_w + 2 + RUN_STATE_W + 2;
            lines.push(Line::from(vec![
                Span::raw(" ".repeat(indent)),
                Span::styled(trunc(gate, width.saturating_sub(indent).max(8)), theme.dim()),
            ]));
        }
    }
    lines.push(Line::raw(""));

    lines.push(up_next_line(snap, width, theme));
    lines.push(done_line(snap, width, theme));

    // Scroll so the selected row stays on screen when the sections are taller than the area.
    let height = area.height as usize;
    let top = if lines.len() > height {
        (selected_line + 1)
            .saturating_sub(height)
            .min(lines.len() - height)
    } else {
        0
    };
    let shown: Vec<Line> = lines.into_iter().skip(top).take(height).collect();
    frame.render_widget(Paragraph::new(shown), area);
}

fn up_next_line(snap: &Snapshot, width: usize, theme: &Theme) -> Line<'static> {
    let next = up_next(snap);
    let head = Span::styled(format!(" UP NEXT ({})", next.count), theme.bold());
    if next.count == 0 {
        return Line::from(vec![
            head,
            Span::raw("   "),
            Span::styled("nothing is waiting to start", theme.dim()),
        ]);
    }
    // the first `ids` ids, with the shared dependency when `dep`
    let listed = |ids: usize, dep: bool| {
        let mut text = next
            .ids
            .iter()
            .take(ids)
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        if ids > 0 && next.count > ids {
            text.push_str(" …");
        }
        if let Some(on) = next.waits_for.as_ref().filter(|_| dep) {
            text.push_str(&format!(" waiting for {on}"));
        }
        text
    };
    let waiting = snap.run_counts().waiting;
    let mut text = listed(next.ids.len(), true);
    if waiting >= snap.max_waiting {
        let held = workers_waiting(waiting);
        let reason = format!("none starts: {held} (max {})", snap.max_waiting);
        // the reason is shown nowhere else in this view: the ids and the dependency make room for it
        let used =
            text_width(&format!(" UP NEXT ({})   ", next.count)) + text_width(" · ") + text_width(&reason);
        let room = width.saturating_sub(used);
        let fewer = |dep: bool| (1..=next.ids.len()).rev().map(move |ids| (ids, dep));
        text = fewer(true)
            .chain(fewer(false))
            .map(|(ids, dep)| listed(ids, dep))
            .find(|t| text_width(t) <= room)
            .map_or_else(|| reason.clone(), |t| format!("{t} · {reason}"));
    }
    Line::from(vec![head, Span::raw(format!("   {text}"))])
}

fn done_line(snap: &Snapshot, width: usize, theme: &Theme) -> Line<'static> {
    let done = done_today(snap);
    let head_text = format!(" DONE TODAY ({})", done.len());
    let head = Span::styled(head_text.clone(), theme.bold());
    if done.is_empty() {
        return Line::from(vec![
            head,
            Span::raw("   "),
            Span::styled("nothing closed yet today", theme.dim()),
        ]);
    }
    // room for the items after the title, three blanks and a closing ` …`
    let room = width.saturating_sub(head_text.chars().count() + 3 + 2);
    let mut shown = String::new();
    let mut taken = 0;
    for id in &done {
        let item = format!("✓ {id}");
        let extra = item.chars().count() + if taken == 0 { 0 } else { 2 };
        if taken > 0 && shown.chars().count() + extra > room {
            break;
        }
        if taken > 0 {
            shown.push_str("  ");
        }
        shown.push_str(&item);
        taken += 1;
    }
    if taken < done.len() {
        shown.push_str(" …");
    }
    Line::from(vec![head, Span::raw("   "), Span::styled(shown, theme.dim())])
}

/// Keys of the Now view: navigation, and the one key each NEEDS YOU row takes.
pub fn handle_key(key: KeyEvent, snap: &Snapshot, state: &mut State) -> Action {
    if let Some(i) = move_selection(&key, state.selected, rows(snap)) {
        state.selected = i;
        return Action::None;
    }
    let row = selected_row(snap, state);
    match key.code {
        KeyCode::Enter => match row {
            Some(NowRow::Loop) => explain_loop(snap),
            // a run in the gate queue: the output of the gate that holds the slot, live
            Some(NowRow::Running(r)) if r.gate.is_some() => Action::OpenGate(r.issue),
            Some(r) => r.issue().map_or(Action::None, |i| Action::OpenOnBoard(i.clone())),
            None => Action::None,
        },
        KeyCode::Char('f') => match row {
            Some(NowRow::Loop) => Action::Status("L focuses the loop's pane; Enter explains it".into()),
            Some(r) => r.issue().map_or(Action::None, |i| Action::Focus(i.clone())),
            None => Action::None,
        },
        KeyCode::Char('a') => answer(snap, row),
        KeyCode::Char('v') => verify(row),
        KeyCode::Char('r') => retry(snap, row),
        KeyCode::Char('e') => match row {
            Some(NowRow::Need(n)) if spent(snap, &n) => snap.extra_round_action(&n.issue),
            Some(row) => Action::Status(format!(
                "{}: e gives an extra round when the review rounds are used up; {}",
                row.name(),
                row.advice()
            )),
            None => Action::None,
        },
        KeyCode::Char('x') => abort(row),
        KeyCode::Char('b') => match row {
            Some(NowRow::Need(n)) => budget_input(snap, n.issue),
            Some(NowRow::Running(r)) => budget_input(snap, r.issue),
            Some(NowRow::Loop) => Action::Status("the loop has no budget; Enter explains it".into()),
            None => Action::None,
        },
        _ => Action::None,
    }
}

/// `b` on a row of an issue: the input line for a new budget of its active run (an over-budget run
/// goes back to working when it is applied), prefilled with the current one.
pub fn budget_input(snap: &Snapshot, id: IssueId) -> Action {
    match snap.run_for(&id) {
        Some(run) => Action::OpenInput {
            prompt: format!("new budget for {id} in USD (cost ${:.2})", run.cost_usd),
            buf: run.budget_usd.map(|b| b.to_string()).unwrap_or_default(),
            target: InputTarget::Budget(id),
        },
        None => Action::Status(format!("{id} has no active run")),
    }
}

/// `Enter` on the loop row: the notice with what it means and the command, in a window (the way the
/// Queue view shows gate output). The window is a comment of the pseudo issue `loop-1`.
fn explain_loop(snap: &Snapshot) -> Action {
    let Some(body) = snap.loop_explanation() else {
        return Action::None;
    };
    Action::OpenComment(Comment {
        id: 0,
        issue_id: IssueId::new("loop", 1),
        author: "klobuk serve".into(),
        kind: CommentType::Status,
        to_lane: LANE_HUMAN.to_string(),
        body,
        reply_to: None,
        resolved_at: None,
        created_at: snap.now.clone(),
    })
}

/// `a`: a blocked or stalled worker gets the answer overlay (a reply moves a stalled run back to
/// working), a QUESTION comment a typed answer.
fn answer(snap: &Snapshot, row: Option<NowRow>) -> Action {
    match row {
        Some(NowRow::Need(n)) => match n.source {
            NeedSource::BlockedRun | NeedSource::Permission(_) | NeedSource::Run(RunState::Stalled) => {
                Action::OpenAnswer(n.issue)
            }
            NeedSource::Question(question) => answer_question(snap, n.issue, question),
            NeedSource::Reply(_) => stopped_reply_input(snap, n.issue),
            _ if n.is_parked() => Action::Status(format!("{}: {PARKED_ADVICE}", n.issue)),
            _ => Action::Status(format!(
                "{}: a answers a question; this row takes {}",
                n.issue,
                n.act.hint()
            )),
        },
        Some(NowRow::Running(r)) => Action::Status(format!("{} is running; nothing to answer", r.issue)),
        Some(NowRow::Loop) => {
            Action::Status("the loop needs a restart, not an answer; Enter explains it".into())
        }
        None => Action::None,
    }
}

/// `v`: rerun verification of a failed run. `klobuk run verify` refuses a worker that is still active
/// (stalled, over budget), so those rows never get here.
fn verify(row: Option<NowRow>) -> Action {
    match row {
        Some(NowRow::Need(n)) if n.source == NeedSource::Run(RunState::Failed) => Action::Verify(n.issue),
        Some(row) => Action::Status(format!(
            "{}: v verifies a failed run; {}",
            row.name(),
            row.advice()
        )),
        None => Action::None,
    }
}

/// `x`: abort an over-budget worker, after a confirmation.
fn abort(row: Option<NowRow>) -> Action {
    match row {
        Some(NowRow::Need(n)) if n.source == NeedSource::Run(RunState::OverBudget) => Action::Confirm {
            what: format!("abort {}?", n.issue),
            then: Box::new(Action::Abort(n.issue)),
        },
        Some(row) => Action::Status(format!(
            "{}: x aborts an over-budget run; {}",
            row.name(),
            row.advice()
        )),
        None => Action::None,
    }
}

/// `r`: re-queue a failed or blocked merge item.
fn retry(snap: &Snapshot, row: Option<NowRow>) -> Action {
    match row {
        Some(NowRow::Need(n)) if n.is_parked() => Action::Status(format!("{}: {PARKED_ADVICE}", n.issue)),
        Some(NowRow::Need(n)) if spent(snap, &n) => {
            Action::Status(format!("{}: {}", n.issue, snap.rounds_step(&n.issue)))
        }
        Some(NowRow::Need(n)) if matches!(n.source, NeedSource::Merge(_)) => Action::Retry(n.issue),
        Some(row) => Action::Status(format!(
            "{}: r retries a failed or blocked merge; {}",
            row.name(),
            row.advice()
        )),
        None => Action::None,
    }
}
