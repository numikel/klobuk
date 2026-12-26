//! `klobuk serve [--interval N] [--once | --until-done [--max-ticks N]]` — the orchestrator loop:
//! watch active runs → process the merge queue → promote ready issues → close completed epics
//! → (with `--dispatch`) start workers for the planned slots → sleep.
//!
//! A gate run takes 10 to 40 minutes, so in the loop it does not happen inside the tick. The tick
//! hands the gates to a `GateSlot` (one run in flight at a time, a thread that runs the gate commands
//! and nothing else) and the tick that finds the result concludes it. A tick therefore reads: conclude
//! a finished gate run → watch the agents → read review verdicts → promote, close epics, dispatch →
//! start the next gate run (a pending check of main, else the head of the merge queue, else the
//! verification of a finished run) → notify. Dispatch never waits for the queue, and a tick ends in
//! seconds. The tick report shows the run in flight as `gate_run`. When the loop starts, an item that a
//! stopped serve left in `rebasing`/`gating` goes back to the queue. `--once` has no loop to return to:
//! it runs the gates inside the call and returns when they are done.
//!
//! `--until-done` also checks after each tick whether to stop (`all_done`, `stuck`, `max_ticks`)
//! and prints a final `{ticks, reason, open, runs, questions_waiting, waiting}` summary.
//!
//! **Waiting is the default.** Nothing runs, nothing can start and open issues remain: that is either
//! a loop *parked on the owner* or a true dead end, and the line between them is `owner_waits`, the
//! definition that the NEEDS YOU rows and the reminders use (a BLOCKER announcement apart, which
//! fades by itself). Parked on the owner: a worker waiting for input, an unanswered QUESTION to the
//! human, a blocked issue, a stalled, over-budget or failed run, a failed or blocked merge item. The
//! loop keeps ticking, announces once what it waits for, writes it to the pulse and goes on when the
//! answer arrives. A dead end ends with `stuck` (exit 3): nothing asks for the owner, so no answer
//! can change anything (a dependency on a cancelled issue or in a cycle, a ready issue when the loop
//! runs without `--dispatch`). `--exit-when-waiting` ends a parked loop with `stuck` too, for
//! scripts that want the exit code. `--max-ticks` ends either mode.
//!
//! One loop per repository: a running loop holds `serve_pulse::LoopLock` for its whole life, whoever
//! started it, so a second one is refused and a crashed one is taken over at once.
//! `klobuk serve --stop [--reason TEXT]` (and the TUI's stop key, through [`request_loop_stop`]) leaves a
//! request the loop reads between its steps: it starts nothing more, waits for the gate run in flight,
//! concludes it and records the reason. [`start_loop`] starts a loop in a Herdr workspace of its own for
//! `klobuk tui --serve` and the TUI's start key.
//!
//! With `[serve] keep_awake` the loop holds off sleep (see `keep_awake`) while an agent, a gate or a review
//! works and while the loop has a move of its own to make, in its next tick or when a pause for the 5-hour
//! window ends; judged after every tick and around every worker start. `--once` holds nothing.
//!
//! With `[serve] min_battery_percent` the loop, on battery below that level, starts no agent, gate or
//! review (`keep_awake::battery_wait`). It goes on watching its runs, what already works is finished and
//! concluded, and it goes on by itself once the charger is connected; for `--until-done` the wait is
//! never `stuck`.
//!
//! The config is re-read at the start of every tick (see `ConfigWatch`), so edits take effect
//! without restarting the loop. Tick reports and the summary carry `questions_waiting`: the
//! unanswered QUESTIONs to the human plus the runs in `blocked`, i.e. what waits for the operator.
//!
//! The loop writes a pulse (`.factory/runs/serve.json`, see `klobuk_store::serve_pulse`) at start and after
//! every tick, and the reason when it stops on its own (`all_done`, `max_ticks`, `stuck`, `error: ..`).
//! The TUI header and banner and `klobuk repo doctor` read it; a killed loop leaves a pulse that goes
//! stale. A second loop on a repo whose pulse is fresh and whose pid is alive is refused, a stale or
//! stopped pulse is taken over. `--interval` and `--max-ticks` win over `[serve]`; the config is
//! re-read every tick. `--once` writes no pulse.
//!
//! The loop also tells the human what waits for them (`[notify]`, see `remind`): each tick report
//! lists the `alerts` sent for things that just started to wait and the `reminders` for things that
//! waited too long. One-shot commands never notify, only `serve`.

use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use klobuk_core::limits::pause_text;
use klobuk_core::ports::LoopHost;
use klobuk_core::remind::{EventIndex, WaitKind};
use klobuk_core::{
    IssueFilter, IssueId, IssueStore, IssueType, MergeState, OpenWorkspace, RunState, WorkspaceRef,
};
use klobuk_store::serve_pulse::{self, LoopState, Pulse, PulseWait, ServeMode, StopRequest};
use serde::Serialize;
use serde_json::json;

use crate::cli::{Cli, ServeArgs};
use crate::ctx::{limits_path, local_now, read_limits, ConfigWatch, Ctx, LimitsFile};
use crate::keep_awake::{self, agent_at_work, loop_goes_on, should_hold, KeepAwake, Load};
use crate::output::{print_ok, AppError, ErrorCode, Rendered};
use crate::telemetry::otlp::{self, Gauges, Telemetry};
use crate::telemetry::{self, EventLog, Level, LogFormat};
use crate::update_check;
use crate::usage_probe::Probe;
use crate::worker::{self, Finished, GateMode, GateRun, GateSlot, Job, Transition, WatchResult, Worker};
use crate::worker::{answer_on_its_way, finished_again};
use klobuk_core::remind::PARKED_ERROR;

use super::merge::{self, tick_all, TickResult};
use super::remind::{self, RemindState};
use super::repo::{blocked_merge, check_uncommitted, warning_text, BlockedMerge, Uncommitted};

/// The reason of a `klobuk serve --stop` that names none.
pub const CLI_STOP_REASON: &str = "stopped with `klobuk serve --stop`";
/// What starts a loop by hand, for when klobuk cannot start one.
pub const MANUAL_START: &str = "klobuk serve --dispatch";
/// How often a sleeping or draining loop looks for a stop request.
const STOP_POLL: Duration = Duration::from_millis(200);

#[derive(Serialize)]
pub struct TickReport {
    pub promoted: Vec<IssueId>,
    pub closed_epics: Vec<IssueId>,
    pub watch: WatchResult,
    pub merge: TickResult,
    pub started: Vec<IssueId>,
    pub start_errors: Vec<serde_json::Value>,
    /// The gate run in flight when the tick ended (whose it is, which gate, for how many seconds);
    /// `null` when none. Always `null` for `--once`, which waits for its gates.
    pub gate_run: Option<GateRun>,
    /// This tick started a gate run or concluded one, which is news for the operator even when nothing
    /// else changed.
    #[serde(skip)]
    pub gate_event: bool,
    /// Unanswered QUESTIONs to the human plus runs in `blocked`; always present, `0` when none.
    pub questions_waiting: usize,
    /// Notifications sent in this tick for things that just started to wait for the human
    /// (`[notify] on_new`).
    pub alerts: Vec<remind::Sent>,
    /// Reminders sent in this tick for things that waited too long (`[notify]`).
    pub reminders: Vec<remind::Sent>,
    /// Why nothing starts and nothing is sent, while a usage limit holds the loop; `null` otherwise.
    pub paused: Option<String>,
    /// Why no agent, gate or review starts, while the battery is below `[serve] min_battery_percent`;
    /// `null` otherwise.
    pub battery_wait: Option<String>,
    /// During a pause: seconds since the newest API response behind the usage reading.
    pub reading_age_s: Option<i64>,
    /// The notification sent in this tick about a pause or its end.
    pub limit_notice: Option<String>,
    /// Tracked files of the main checkout with uncommitted changes; `null` when a merge cannot trip
    /// over any.
    pub uncommitted: Option<Uncommitted>,
    /// The tasks started in this tick whose file scope holds one of those files.
    pub blocked_merges: Vec<BlockedMerge>,
}

/// The `uncommitted` and `blocked_merges` of a tick that has started `started`.
fn uncommitted_news(
    ctx: &Ctx,
    started: &[IssueId],
) -> Result<(Option<Uncommitted>, Vec<BlockedMerge>), AppError> {
    let found = check_uncommitted(ctx);
    let mut blocked = Vec::new();
    for id in started {
        if let Some(issue) = ctx.store.get_issue(id)? {
            blocked.extend(blocked_merge(found.as_ref(), &issue));
        }
    }
    Ok((found, blocked))
}

/// What waits for the operator: the unanswered questions, permission requests and waiting workers
/// that `owner_waits` lists.
fn questions_waiting(ctx: &Ctx) -> Result<usize, AppError> {
    Ok(owner_waits(ctx)?
        .iter()
        .filter(|w| {
            matches!(
                w.kind,
                WaitKind::Question | WaitKind::Permission | WaitKind::RunBlocked
            )
        })
        .count())
}

/// One thing the idle loop waits for the owner on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerWait {
    pub issue: IssueId,
    pub kind: WaitKind,
    /// A few plain words on why (a question's text, a merge error); may be empty.
    pub reason: String,
    /// The worker ended its turn: a reply (`klobuk run reply`) is what it waits for.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reply: bool,
}

impl OwnerWait {
    /// What the pulse, the TUI header and the notice call it.
    fn what(&self) -> &'static str {
        match self.kind {
            WaitKind::RunBlocked if self.reply => "waits for your reply",
            WaitKind::Question => "question",
            WaitKind::Permission => "permission request",
            WaitKind::RunBlocked => "worker waits for input",
            WaitKind::RunStalled => "worker stalled",
            WaitKind::RunOverBudget => "worker over budget",
            WaitKind::RunFailed => "run failed",
            WaitKind::IssueBlocked => "issue blocked",
            WaitKind::MergeFailed => "merge failed",
            WaitKind::MergeBlocked => "merge blocked",
            WaitKind::Blocker => "blocker",
        }
    }

    fn line(&self) -> String {
        let mut line = match self.reason.as_str() {
            "" => format!("{}: {}", self.issue, self.what()),
            r => format!("{}: {} — {r}", self.issue, self.what()),
        };
        if self.reply {
            let id = &self.issue;
            line.push_str(&format!(
                " (`klobuk run reply {id} \"<text>\"`; the worker goes on after it)"
            ));
        }
        if self.kind == WaitKind::Permission {
            line.push_str(" (`klobuk run permit` shows it in full)");
        }
        line
    }
}

/// What waits for the owner right now, most urgent first: the NEEDS YOU / reminder rule
/// (`remind::collect`). A BLOCKER comment is left out: it is an announcement that fades after hours, not
/// a state, and whatever it blocks shows up as a blocked issue or run.
fn owner_waits(ctx: &Ctx) -> Result<Vec<OwnerWait>, AppError> {
    let now = time::OffsetDateTime::now_utc();
    Ok(remind::collect(ctx, &EventIndex::default(), now)?
        .into_iter()
        .filter(|w| w.kind != WaitKind::Blocker)
        .map(|w| OwnerWait {
            // a stopped worker's run takes the key of the comment it waits on
            reply: w.kind == WaitKind::RunBlocked && !w.key.starts_with("run:"),
            issue: w.issue,
            kind: w.kind,
            reason: w.reason,
        })
        .collect())
}

/// Whether the loop itself has a move to make, in its next tick or when a pause for the 5-hour window
/// ends: what holds sleep off while no agent and no gate works. Not what waits for the owner or GitHub.
/// `moved` says that the tick left work behind (see [`frees_work`]).
fn next_tick_work(ctx: &Ctx, dispatch: bool, moved: bool) -> Result<bool, AppError> {
    if dispatch && moved {
        return Ok(true);
    }
    // asked first: the merge queue uses no account usage, so it goes on through a pause
    for item in ctx.store.merge_queue()? {
        if merge::loop_owes(ctx, &item)? {
            return Ok(true);
        }
    }
    let pause = ctx.brake().pause();
    if !loop_goes_on(pause) {
        return Ok(false);
    }
    // a run that `finish` left, or a gate stopped by the infrastructure: no gate may stand behind it
    if Worker::new(ctx)?.next_to_verify()?.is_some() {
        return Ok(true);
    }
    for run in ctx.store.runs(None, true)? {
        if answer_on_its_way(&ctx.store, &run)? {
            return Ok(true);
        }
    }
    // the plan shells out to git, so it is asked for last
    Ok(dispatch
        && !super::run::current_plan(ctx)?.slots.is_empty()
        && (pause.is_some() || ctx.may_start_session()?))
}

/// The agents at work: the runs that keep the computer awake with `[serve] keep_awake`.
pub(crate) fn agents_at_work(ctx: &Ctx) -> Result<usize, AppError> {
    let asked = ctx.store.pending_permissions()?;
    let pause = ctx.brake().pause();
    let mut agents = 0;
    for run in ctx.store.runs(None, true)? {
        // a worker asks and waits inside its session, so its run stays `working`: it waits only while
        // its own dialog is open or its own request is pending
        let waits = asked.iter().any(|p| p.run_id == run.id)
            || !worker::open_dialog_questions(&ctx.store, &run)?.is_empty();
        agents += usize::from(agent_at_work(
            run.state,
            waits,
            worker::limit_stop(ctx, &run)?,
            worker::waits_to_be_sent(ctx, &run)?,
            pause,
        ));
    }
    Ok(agents)
}

/// Whether sleep is to be held off with this much work, by the config and the power source.
fn holds_sleep_off(ctx: &Ctx, gate_running: bool, agents: usize, loop_has_next: bool) -> bool {
    should_hold(&Load {
        enabled: ctx.config.serve.keep_awake,
        on_battery: keep_awake::power().on_battery,
        gate_running,
        agents_at_work: agents,
        loop_has_next,
    })
}

/// Whether the tick did something that only the next one acts on: a merge, whose dependents are promoted
/// and whose lane is planned then, or an epic closed after that tick had promoted.
fn frees_work(items: &[klobuk_core::MergeItem], closed_epics: &[IssueId]) -> bool {
    !closed_epics.is_empty() || items.iter().any(|m| m.state == MergeState::Merged)
}

/// Takes or releases the request from what the store and the gate slot say now. A store that cannot be
/// read leaves it as it is.
fn follow_keep_awake(ctx: &Ctx, awake: &mut KeepAwake, gate_running: bool, dispatch: bool, moved: bool) {
    if !ctx.config.serve.keep_awake {
        awake.set(false);
        return;
    }
    let work = || -> Result<(bool, usize, bool), AppError> {
        Ok((
            gate_running || merge::main_check_owed(ctx)?,
            agents_at_work(ctx)?,
            next_tick_work(ctx, dispatch, moved)?,
        ))
    };
    match work() {
        Ok((gate, agents, next)) => awake.set(holds_sleep_off(ctx, gate, agents, next)),
        Err(e) => telemetry::warn(&format!("klobuk serve: keep_awake: {}", e.message)),
    }
}

/// The line that tells the operator something needs them; empty when nothing does.
fn waiting_line(n: usize) -> String {
    if n == 0 {
        String::new()
    } else {
        format!("\n{n} waiting for you")
    }
}

/// One tick. With no `gate` slot (`--once`) the gates run inside the call, in the order the loop used
/// before gate runs left the tick; with one (the loop) they are handed to the slot.
///
/// `beat` tells the pulse that the tick is alive; it runs around every worker start, which can block
/// for the whole start window. `halted` says a stop was asked for: no worker and no gate run starts.
fn tick(
    ctx: &Ctx,
    dispatch: bool,
    reminders: &mut RemindState,
    gate: Option<&mut GateSlot>,
    beat: &mut dyn FnMut(),
    halted: &dyn Fn() -> bool,
) -> Result<TickReport, AppError> {
    keep_awake::guard_battery(ctx.config.serve.min_battery_percent);
    match gate {
        None => tick_inline(ctx, dispatch, reminders, beat),
        Some(slot) => tick_background(ctx, dispatch, reminders, slot, beat, halted),
    }
}

/// What `promote_and_dispatch` did.
struct Dispatched {
    promoted: Vec<IssueId>,
    closed_epics: Vec<IssueId>,
    started: Vec<IssueId>,
    start_errors: Vec<serde_json::Value>,
}

/// Promotes what became ready, closes finished epics and, with `--dispatch`, starts the planned slots.
fn promote_and_dispatch(
    ctx: &Ctx,
    worker: &Worker<'_>,
    dispatch: bool,
    beat: &mut dyn FnMut(),
    halted: &dyn Fn() -> bool,
) -> Result<Dispatched, AppError> {
    let promoted = ctx.store.promote_ready()?;
    let closed_epics = ctx.store.close_completed_epics()?;
    let mut started = Vec::new();
    let mut start_errors = Vec::new();
    if dispatch {
        let plan = super::run::current_plan(ctx)?;
        let slots = plan.slots.into_iter().map(|s| s.issue).collect();
        // asked before every start: a session that just started counts against the next one
        let may_start = || !halted() && ctx.may_start_session().unwrap_or(false);
        (started, start_errors) = start_slots(slots, beat, may_start, |id| worker.start(id, None).map(drop));
    }
    Ok(Dispatched {
        promoted,
        closed_epics,
        started,
        start_errors,
    })
}

/// Starts the planned issues one after another. A start blocks for up to the start window, so a batch
/// outlasts any pulse limit unless `beat` runs around each one (before it, and after it, failed or not).
fn start_slots(
    slots: Vec<IssueId>,
    beat: &mut dyn FnMut(),
    mut may_start: impl FnMut() -> bool,
    mut start: impl FnMut(&IssueId) -> Result<(), AppError>,
) -> (Vec<IssueId>, Vec<serde_json::Value>) {
    let mut started = Vec::new();
    let mut start_errors = Vec::new();
    for issue in slots {
        if !may_start() {
            break;
        }
        beat();
        let outcome = start(&issue);
        beat();
        match outcome {
            Ok(()) => started.push(issue),
            Err(e) => start_errors.push(json!({ "issue": issue, "code": e.code, "message": e.message })),
        }
    }
    (started, start_errors)
}

/// Order matters: merges close issues, and only then can their dependents be promoted.
fn tick_inline(
    ctx: &Ctx,
    dispatch: bool,
    reminders: &mut RemindState,
    beat: &mut dyn FnMut(),
) -> Result<TickReport, AppError> {
    let worker = Worker::new(ctx)?;
    let held = keep_awake::battery_wait().is_some();
    // paused for the usage limits or on a low battery: no verification
    let watch = if held || ctx.brake().pause().is_some() {
        worker.watch_in(GateMode::Background)?
    } else {
        worker.watch()?
    };
    // the queue goes on during a pause: gates and merges use no account usage, and what they would
    // start or send is held where it is started or sent
    // asked again: a verification above can take long enough for the battery to fall below the floor
    let merge = if keep_awake::battery_wait().is_some() {
        // no gate runs here: verdicts and pull requests are still looked at
        merge::retry_removals(ctx)?;
        merge::poll(ctx, holds_main(ctx))?
    } else {
        tick_all(ctx, false)?
    };
    let done = promote_and_dispatch(ctx, &worker, dispatch, beat, &|| false)?;
    let limits = limits_news(ctx, &worker, reminders)?;
    // Last, so the notifications see the state this tick has just produced.
    let remind::Notices { alerts, reminders } =
        remind::send_due(ctx, &*worker.rt, reminders, time::OffsetDateTime::now_utc())?;
    let (uncommitted, blocked_merges) = uncommitted_news(ctx, &done.started)?;
    Ok(TickReport {
        promoted: done.promoted,
        closed_epics: done.closed_epics,
        watch,
        merge,
        started: done.started,
        start_errors: done.start_errors,
        gate_run: None,
        gate_event: false,
        questions_waiting: questions_waiting(ctx)?,
        alerts,
        reminders,
        paused: limits.paused,
        battery_wait: keep_awake::battery_wait(),
        reading_age_s: limits.reading_age_s,
        limit_notice: limits.notice,
        uncommitted,
        blocked_merges,
    })
}

/// What a tick reports about the usage limits: the fields of [`TickReport`] of the same meaning.
struct LimitNews {
    paused: Option<String>,
    reading_age_s: Option<i64>,
    notice: Option<String>,
}

/// The pause in force at the end of a tick, the age of the reading behind it, and the notification
/// about the pause or about its end.
fn limits_news(ctx: &Ctx, worker: &Worker<'_>, reminders: &mut RemindState) -> Result<LimitNews, AppError> {
    // a loop with nothing to start or send asks nowhere else, and a reset by hand must still end its
    // pause: `Ctx::pause` probes first once the reading is old, unless the pause waits for the owner
    let pause = ctx.brake().pause().and_then(|_| ctx.pause());
    let now = local_now();
    let notice = remind::notify_limits(ctx, &*worker.rt, reminders, pause.as_ref(), now)?;
    let reading_age_s = pause
        .and(ctx.limits_file.as_ref())
        .and_then(|f| read_limits(&f.path))
        .and_then(|r| r.observed_at())
        .map(|at| (now.unix_timestamp() - at).max(0));
    Ok(LimitNews {
        paused: pause.map(|p| pause_text(&p, now)),
        reading_age_s,
        notice,
    })
}

/// The loop's tick: it never waits for a gate run. A result that is ready is concluded first (merges
/// close issues, and only then can their dependents be promoted); the cheap watching comes next, so a
/// blocked or asking worker and a reviewer's verdict are seen while gates run; promotion and dispatch
/// come before a new gate run starts, so a long queue never delays a worker start. A red `main` after a
/// merge halts the tick: no further gate run starts on top of it.
///
/// A pause for the usage limits does not stop the merge queue, which uses no account usage: what a gate
/// run or a rebase would send to a worker is held until the pause ends (see `Worker::send_back_fix`).
/// Only a new verification waits for the limits; one that already runs is concluded, so that it does not
/// keep the gate slot.
fn tick_background(
    ctx: &Ctx,
    dispatch: bool,
    reminders: &mut RemindState,
    slot: &mut GateSlot,
    beat: &mut dyn FnMut(),
    halted: &dyn Fn() -> bool,
) -> Result<TickReport, AppError> {
    let worker = Worker::new(ctx)?;
    let started_before = slot.started();
    let mut gate_event = false;
    let mut transitions = Vec::new();
    let mut items = Vec::new();
    if let Some(finished) = slot.take_finished() {
        gate_event = true;
        conclude(ctx, &worker, finished, &mut transitions, &mut items)?;
    }
    let main_red = items.iter().any(merge::is_main_red);
    // a directory a clean-up could not remove is tried again when its pause is over
    merge::retry_removals(ctx)?;
    // what the clean-up did for the merges concluded above; poll and start_next report their own
    let mut cleanup = merge::take_cleanup();

    let mut watch = worker.watch_in(GateMode::Background)?;
    transitions.append(&mut watch.transitions);
    watch.transitions = transitions;
    // a merge would change the tree that a running check of main is testing (or that just came back red)
    let battery_holds = keep_awake::battery_wait().is_some() && holds_main(ctx);
    let polled = merge::poll(ctx, main_red || slot.checks_main() || battery_holds)?;
    items.extend(polled.items);
    cleanup.append(polled.cleanup);
    let done = promote_and_dispatch(ctx, &worker, dispatch, beat, halted)?;

    if !main_red && !halted() && keep_awake::battery_wait().is_none() {
        let next = merge::start_next(ctx, slot)?;
        items.extend(next.items);
        cleanup.append(next.cleanup);
        // asked after the watch, which may just have seen a usage-limit message
        if ctx.brake().pause().is_none() {
            watch.transitions.extend(worker.start_verification(slot)?);
        }
    }
    gate_event |= slot.started() != started_before;

    let limits = limits_news(ctx, &worker, reminders)?;
    let remind::Notices { alerts, reminders } =
        remind::send_due(ctx, &*worker.rt, reminders, time::OffsetDateTime::now_utc())?;
    let (uncommitted, blocked_merges) = uncommitted_news(ctx, &done.started)?;
    Ok(TickReport {
        promoted: done.promoted,
        closed_epics: done.closed_epics,
        watch,
        merge: TickResult {
            processed: items.len(),
            items,
            cleanup,
        },
        started: done.started,
        start_errors: done.start_errors,
        gate_run: slot.current(),
        gate_event,
        questions_waiting: questions_waiting(ctx)?,
        alerts,
        reminders,
        paused: limits.paused,
        battery_wait: keep_awake::battery_wait(),
        reading_age_s: limits.reading_age_s,
        limit_notice: limits.notice,
        uncommitted,
        blocked_merges,
    })
}

/// Whether nothing may be merged while the battery holds the gates back: with `merge.verify_main_after`
/// a merge owes a check of the default branch, which only `merge::start_next` runs. `--once` never
/// calls it, so a check left behind there would not run at all.
fn holds_main(ctx: &Ctx) -> bool {
    ctx.config.merge.verify_main_after
}

/// Records what a finished gate run decided.
fn conclude(
    ctx: &Ctx,
    worker: &Worker<'_>,
    finished: Finished,
    transitions: &mut Vec<Transition>,
    items: &mut Vec<klobuk_core::MergeItem>,
) -> Result<(), AppError> {
    match finished.job {
        Job::Verify(job) => transitions.extend(worker.conclude_verification(job, finished.results)?),
        Job::Merge(job) => items.extend(merge::conclude_merge(ctx, job, finished.results)?),
        Job::Main(job) => items.push(merge::conclude_main(ctx, job, finished.results)?),
    }
    Ok(())
}

fn text(t: &TickReport) -> String {
    let mut s = format!(
        "tick: promoted {} · watched {} run(s), {} transition(s) · merged {} item(s)",
        t.promoted.len(),
        t.watch.checked,
        t.watch.transitions.len(),
        t.merge
            .items
            .iter()
            .filter(|m| m.state == klobuk_core::MergeState::Merged)
            .count()
    );
    if !t.watch.transitions.is_empty() {
        s.push('\n');
        s.push_str(&worker::transitions_text(&t.watch));
    }
    for m in &t.merge.items {
        s.push_str(&format!("\nmerge #{} {} -> {}", m.id, m.issue_id, m.state));
    }
    for c in &t.merge.cleanup.cleaned {
        s.push_str(&format!("\ncleaned {} ({})", c.target, c.issue));
    }
    for c in &t.merge.cleanup.refused {
        s.push_str(&format!(
            "\nkept {} ({}): {}",
            c.target,
            c.issue,
            c.reason.as_deref().unwrap_or("")
        ));
    }
    for id in &t.closed_epics {
        s.push_str(&format!("\nclosed epic {id}"));
    }
    for id in &t.started {
        s.push_str(&format!("\nstarted {id}"));
    }
    if let Some(g) = &t.gate_run {
        s.push_str(&format!(
            "\ngate run: {} of {} · gate {} · {}s",
            g.kind, g.issue, g.gate, g.seconds
        ));
    }
    for e in &t.start_errors {
        s.push_str(&format!("\nstart failed {}: {}", e["issue"], e["message"]));
    }
    for (label, list) in [("notified", &t.alerts), ("reminded", &t.reminders)] {
        for r in list {
            s.push_str(&format!("\n{label}: {}", r.text));
            if let Some(e) = &r.notify_error {
                s.push_str(&format!("\n  notification failed: {e}"));
            }
            if let Some(e) = &r.command_error {
                s.push_str(&format!("\n  command failed: {e}"));
            }
        }
    }
    if let Some(line) = &t.limit_notice {
        s.push_str(&format!("\nnotified: {line}"));
    }
    if let Some(line) = &t.battery_wait {
        s.push_str(&format!("\n{line}"));
    }
    if let Some(line) = &t.paused {
        s.push_str(&format!("\n{line}"));
        if let Some(age) = t.reading_age_s {
            s.push_str(&format!(" (reading {} old)", serve_pulse::fmt_age(age)));
        }
    }
    s.push_str(&waiting_line(t.questions_waiting));
    // repeated with every report that is printed, for as long as the files stay uncommitted
    if let Some(u) = &t.uncommitted {
        s.push_str(&format!("\n{}", warning_text(u, &t.blocked_merges)));
    }
    s
}

/// Follows the events for `--log-format json`.
fn follow_events(ctx: &Ctx, a: &ServeArgs, keep: bool) -> Option<EventLog> {
    (a.log_format == LogFormat::Json).then(|| EventLog::open(&ctx.store, &ctx.root, keep))
}

fn drain(events: &mut Option<EventLog>, ctx: &Ctx) {
    if let Some(log) = events {
        log.drain(&ctx.store);
    }
}

/// Hands the telemetry what the store shows now. A read that fails leaves the gauges out, without a
/// word at every tick: a store that cannot be read fails the tick, which says so.
fn send_gauges(telemetry: &Telemetry, ctx: &Ctx) {
    if telemetry.is_sending() {
        if let Ok(gauges) = gauges(ctx) {
            telemetry.gauges(gauges);
        }
    }
}

fn gauges(ctx: &Ctx) -> Result<Gauges, AppError> {
    let runs = ctx.store.runs(None, true)?;
    let queue = ctx.store.merge_queue()?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let reading = ctx.limits_file.as_ref().and_then(|f| read_limits(&f.path));
    let mut limits = Vec::new();
    if let Some(reading) = reading {
        for (name, window) in [("five_hour", reading.five_hour), ("weekly", reading.seven_day)] {
            if let Some(w) = window {
                // a window that has reset since the reading is not used any more
                limits.push((name, if w.resets_at > now { w.used_percentage } else { 0.0 }));
            }
        }
    }
    let (workers_active, queue_size) =
        work_counts(runs.iter().map(|r| r.state), queue.iter().map(|m| m.state));
    Ok(Gauges {
        workers_active,
        queue_size,
        waiting_for_owner: owner_waits(ctx)?.len() as u64,
        limits,
    })
}

/// The workers at work (reviewers included) and the items of the merge queue on their way: an item
/// that failed, is blocked or is done waits for nobody's turn.
fn work_counts(runs: impl Iterator<Item = RunState>, queue: impl Iterator<Item = MergeState>) -> (u64, u64) {
    let workers = runs.filter(|s| run_is_busy(*s)).count();
    let queued = queue
        .filter(|s| merge_is_busy(*s) || *s == MergeState::Reviewing)
        .count();
    (workers as u64, queued as u64)
}

/// What a tick report says that no event does: the JSON output has the events in its place.
fn log_report(t: &TickReport, checkout_changed: bool, pause_changed: bool, wait_changed: bool) {
    for e in &t.start_errors {
        let issue = e["issue"].as_str().and_then(|s| s.parse::<IssueId>().ok());
        let why = e["message"].as_str().unwrap_or_default();
        let text = format!("start failed: {why}");
        telemetry::message(Level::Warn, issue.as_ref(), None, &text);
    }
    for r in t.alerts.iter().chain(&t.reminders) {
        for (what, error) in [("notification", &r.notify_error), ("command", &r.command_error)] {
            if let Some(e) = error {
                let text = format!("{what} failed: {e}");
                telemetry::message(Level::Warn, Some(&r.issue), None, &text);
            }
        }
    }
    if let Some(line) = &t.limit_notice {
        telemetry::info(&format!("notified: {line}"));
    }
    if let Some(line) = t.paused.as_ref().filter(|_| pause_changed) {
        telemetry::warn(line);
    }
    if let Some(line) = t.battery_wait.as_ref().filter(|_| wait_changed) {
        telemetry::warn(line);
    }
    if let Some(u) = &t.uncommitted {
        if checkout_changed || !t.blocked_merges.is_empty() {
            telemetry::warn(&warning_text(u, &t.blocked_merges));
        }
    }
}

/// The waiting notice as one message for each thing the loop waits for.
fn log_waiting(n: &WaitingNotice) {
    for w in &n.waiting {
        let text = format!("waits for you: {}", w.line());
        telemetry::message(Level::Info, Some(&w.issue), None, &text);
    }
}

/// Why `--until-done` stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    AllDone,
    MaxTicks,
    Stuck,
}

impl StopReason {
    fn as_str(self) -> &'static str {
        match self {
            StopReason::AllDone => "all_done",
            StopReason::MaxTicks => "max_ticks",
            StopReason::Stuck => "stuck",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RunBrief {
    pub issue: IssueId,
    pub state: RunState,
}

/// What the store looks like right after a tick, as far as the stop decision cares.
#[derive(Debug, Clone)]
struct Assessment {
    /// Open (non-terminal) issues that are not epics.
    open: Vec<IssueId>,
    /// Every non-terminal run, including `blocked`, `stalled` and `over_budget`.
    runs: Vec<RunBrief>,
    /// A run is starting/working/finishing/verifying or a merge item is in flight.
    busy: bool,
    /// A gate run is in flight, or the check of main after a merge is still owed. Such a run is not
    /// over until it has been concluded, even when no issue is open any more.
    gate_busy: bool,
    /// This serve will start a worker next tick: `--dispatch` is on, the allocation plan has a slot
    /// and the one-session rule lets it start (a pause is `paused`). Without `--dispatch` nothing here ever starts work, so a plan slot is no progress.
    can_start: bool,
    /// The loop is paused for the usage limits or waits for the charger: that it starts nothing is no
    /// dead end.
    paused: bool,
    /// See `questions_waiting`.
    questions_waiting: usize,
    /// Everything that waits for the owner (see `owner_waits`), whether or not the loop is idle.
    waits: Vec<OwnerWait>,
}

impl Assessment {
    /// Nothing runs and nothing can start, but something waits for the owner: the loop is parked on them.
    fn parked_on_owner(&self) -> bool {
        !self.busy && !self.can_start && !self.waits.is_empty()
    }
}

fn run_is_busy(s: RunState) -> bool {
    matches!(
        s,
        RunState::Starting | RunState::Working | RunState::Finishing | RunState::Verifying
    )
}

fn merge_is_busy(s: MergeState) -> bool {
    matches!(
        s,
        MergeState::Queued
            | MergeState::Rebasing
            | MergeState::Gating
            | MergeState::Merging
            | MergeState::PrOpen
    )
}

fn assess(ctx: &Ctx, dispatch: bool, gate: &GateSlot) -> Result<Assessment, AppError> {
    let open: Vec<IssueId> = ctx
        .store
        .list_issues(&IssueFilter::default())?
        .into_iter()
        .filter(|i| i.kind != IssueType::Epic && !i.status.is_terminal())
        .map(|i| i.id)
        .collect();
    let runs = ctx.store.runs(None, true)?;
    let gate_busy = gate.is_busy() || merge::main_check_owed(ctx)?;
    // an answer the loop still has to send is work of the loop, not a wait for the owner
    let mut sending = false;
    for run in &runs {
        sending = sending || answer_on_its_way(&ctx.store, run)?;
    }
    let busy = gate_busy
        || sending
        || !finished_again(&ctx.store)?.is_empty()
        || runs.iter().any(|r| run_is_busy(r.state))
        || ctx.store.merge_queue()?.iter().any(|m| {
            // after a failed reviewer start the next tick starts another one by itself
            merge_is_busy(m.state)
                || m.state == MergeState::Reviewing
                    && m.last_error
                        .as_deref()
                        .is_some_and(|e| !e.starts_with(PARKED_ERROR))
        });
    // the battery counts if the tick waited for it, whatever the charger does since
    let paused = ctx.brake().pause().is_some() || keep_awake::waited_for_charger();
    // The plan shells out to git, so only ask for it when its answer decides "stuck". A slot is not
    // enough: without a usage reading a waiting worker holds back the next start. A pause is left out,
    // `decide` judges it by itself.
    let can_start = if !dispatch || open.is_empty() || busy {
        false
    } else {
        !super::run::current_plan(ctx)?.slots.is_empty() && (paused || ctx.may_start_session()?)
    };
    Ok(Assessment {
        open,
        runs: runs
            .into_iter()
            .map(|r| RunBrief {
                issue: r.issue_id,
                state: r.state,
            })
            .collect(),
        busy,
        gate_busy,
        can_start,
        paused,
        questions_waiting: questions_waiting(ctx)?,
        waits: owner_waits(ctx)?,
    })
}

/// Checked after every tick. `all_done` wins over `stuck`, which wins over `max_ticks`, so the
/// most informative reason is reported when several hold at once. A failed tick never yields
/// `stuck`: its half-applied state is not evidence that nothing can move. A gate run still in flight
/// (or a check of main still owed) keeps the loop going even with nothing open and past the tick limit:
/// the gate command is a child of this process and would outlive it, and the next serve would start a
/// second gate run in the same worktree. The run has a timeout, so the wait is bounded.
///
/// `stuck` needs a dead end: nothing runs, nothing can start and nothing waits for the owner. A loop
/// that is only parked on the owner (`Assessment::parked_on_owner`) goes on, unless `exit_when_waiting`.
fn decide(
    a: &Assessment,
    ticks: u64,
    max_ticks: Option<u64>,
    tick_ok: bool,
    exit_when_waiting: bool,
) -> Option<StopReason> {
    if a.open.is_empty() && !a.gate_busy {
        return Some(StopReason::AllDone);
    }
    let idle = !a.busy && !a.can_start && !a.paused;
    if tick_ok && idle && (exit_when_waiting || a.waits.is_empty()) {
        return Some(StopReason::Stuck);
    }
    if max_ticks.is_some_and(|n| ticks >= n) && !a.gate_busy {
        return Some(StopReason::MaxTicks);
    }
    None
}

#[derive(Serialize)]
pub struct Summary {
    pub ticks: u64,
    pub reason: StopReason,
    pub open: Vec<IssueId>,
    pub runs: Vec<RunBrief>,
    pub questions_waiting: usize,
    /// What waits for the owner when the loop stopped; `[]` when nothing does.
    pub waiting: Vec<OwnerWait>,
}

fn summary_text(s: &Summary) -> String {
    let mut out = format!(
        "serve stopped: {} after {} tick(s) · {} open issue(s) · {} unfinished run(s)",
        s.reason.as_str(),
        s.ticks,
        s.open.len(),
        s.runs.len()
    );
    if s.reason != StopReason::AllDone {
        for id in &s.open {
            out.push_str(&format!("\nopen {id}"));
        }
        for r in &s.runs {
            out.push_str(&format!("\nrun {} {}", r.issue, r.state));
        }
        for w in &s.waiting {
            out.push_str(&format!("\nwaits for you: {}", w.line()));
        }
    }
    out.push_str(&waiting_line(s.questions_waiting));
    out
}

/// Printed once when the loop becomes idle on the owner (and again when what it waits for changes), so
/// that a quiet loop is not mistaken for a dead one.
#[derive(Serialize)]
pub struct WaitingNotice {
    pub ticks: u64,
    pub waiting: Vec<OwnerWait>,
}

fn notice_text(n: &WaitingNotice) -> String {
    let mut out = format!(
        "serve is alive and waiting for you (tick {}): nothing runs, it goes on when you answer",
        n.ticks
    );
    for w in &n.waiting {
        out.push_str(&format!("\nwaits for you: {}", w.line()));
    }
    out
}

/// What identifies a wait for the notice: a new reason on the same issue and kind is not news.
fn wait_keys(waits: &[OwnerWait]) -> Vec<(IssueId, WaitKind)> {
    waits.iter().map(|w| (w.issue.clone(), w.kind)).collect()
}

/// `stuck` is a successful report with exit 3, which `Rendered` cannot express, so it is printed
/// and the process exits here. The `ok:false` envelope stays reserved for errors.
fn finish(
    cli: &Cli,
    ticks: u64,
    reason: StopReason,
    a: Assessment,
    telemetry: &mut Telemetry,
) -> Result<Rendered, AppError> {
    let summary = Summary {
        ticks,
        reason,
        open: a.open,
        runs: a.runs,
        questions_waiting: a.questions_waiting,
        waiting: a.waits,
    };
    let text = summary_text(&summary);
    // handed on here: the caller prints it when the sender has stopped, and a stuck loop exits the
    // process below, which runs no destructor
    otlp::forward(Level::Info, None, None, &text);
    telemetry.stop();
    let rendered = Rendered::new(&summary, text)?;
    if reason == StopReason::Stuck {
        print_ok(cli.json, cli.quiet, &rendered);
        let _ = std::io::stdout().flush();
        std::process::exit(3);
    }
    Ok(rendered)
}

/// Seconds between ticks and the tick limit: a flag wins, else `[serve]` of the config in force.
fn limits(a: &ServeArgs, cfg: &klobuk_core::Config) -> (u64, Option<u64>) {
    (
        a.interval.unwrap_or(cfg.serve.interval_s),
        a.max_ticks.or(cfg.serve.max_ticks),
    )
}

/// How long one worker start may block the loop, in whole seconds (rounded up, at least 1).
fn start_window_s(cfg: &klobuk_core::Config) -> u64 {
    cfg.worker.start_timeout_ms.div_ceil(1000).max(1)
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Whether a new loop may start next to what the pulse on disk says. A fresh pulse of a live process
/// refuses (the message names the pid and the age); a clean stop, a stale pulse or a dead pid is taken
/// over. `alive` is the answer of the process lookup, `None` when it could not be made.
fn takeover_check(
    pulse: Option<&Pulse>,
    now: time::OffsetDateTime,
    alive: Option<bool>,
) -> Result<(), String> {
    match (pulse, serve_pulse::judge(pulse, now, alive)) {
        (Some(p), LoopState::Running { age_s, .. }) => Err(format!(
            "another `klobuk serve` loop is running on this repo (pid {}, last tick {} ago, started {}); \
             stop it first, or wait until it has been silent for {} s and this one takes over",
            p.pid,
            serve_pulse::fmt_age(age_s),
            p.started_at,
            serve_pulse::stale_after_s(p)
        )),
        _ => Ok(()),
    }
}

/// Writes the pulse every tick and the reason of a clean stop. A failed write only warns (once): the
/// loop's work matters more than its signal.
struct Heartbeat {
    root: std::path::PathBuf,
    pulse: Pulse,
    warned: bool,
    /// The events the loop writes out; `None` unless the output is JSON.
    events: Option<EventLog>,
    /// Logs, metrics and traces over OTLP, as `[telemetry]` says.
    telemetry: Telemetry,
}

impl Heartbeat {
    /// Starts the pulse and writes it at once, so the TUI sees the loop before its first tick ends.
    fn start(root: &std::path::Path, mode: ServeMode, cfg: &klobuk_core::Config, a: &ServeArgs) -> Heartbeat {
        let mut hb = Heartbeat {
            root: root.to_path_buf(),
            pulse: Pulse::start(mode, 0, None, &now_rfc3339()),
            warned: false,
            events: None,
            telemetry: Telemetry::new(root),
        };
        hb.set_limits(cfg, a);
        hb.pulse.lock = true;
        // Herdr sets these in every pane, so the loop knows where it runs whoever started it there
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        if var("HERDR_ENV").as_deref() == Some("1") {
            hb.pulse.workspace_id = var("HERDR_WORKSPACE_ID");
            hb.pulse.pane_id = var("HERDR_PANE_ID");
        }
        hb.save();
        hb
    }

    /// The limits in force this tick (an edit of `[serve]` or `[worker]` reaches the next tick).
    fn set_limits(&mut self, cfg: &klobuk_core::Config, a: &ServeArgs) {
        (self.pulse.interval_s, self.pulse.max_ticks) = limits(a, cfg);
        self.pulse.start_timeout_s = start_window_s(cfg);
    }

    /// The tick in progress is alive (a worker start is about to block, or just did).
    fn touch(&mut self) {
        self.pulse.touch(&now_rfc3339());
        self.save();
    }

    fn beat(&mut self, ticks: u64) {
        self.pulse.tick(ticks, &now_rfc3339());
        self.save();
    }

    fn stop(&mut self, reason: impl Into<String>) {
        self.pulse.stop(reason, &now_rfc3339());
        self.save();
    }

    /// A stop was accepted and the loop is finishing its step.
    fn stopping(&mut self, reason: &str) {
        self.pulse.stopping = Some(reason.to_string());
        self.pulse.waiting.clear();
        self.save();
    }

    /// The pause line the TUI shows, written when it changed.
    fn set_paused(&mut self, paused: Option<&str>) {
        if self.pulse.paused.as_deref() != paused {
            self.pulse.paused = paused.map(str::to_string);
            self.save();
        }
    }

    /// What the idle loop waits for the owner on (empty while it works); written when it changed.
    fn set_waiting(&mut self, waits: &[OwnerWait]) {
        let list = waits
            .iter()
            .map(|w| PulseWait {
                issue: w.issue.to_string(),
                what: w.what().to_string(),
                reason: if w.reply { w.reason.clone() } else { String::new() },
            })
            .collect();
        if self.pulse.set_waiting(list) {
            self.save();
        }
    }

    fn save(&mut self) {
        if let Err(e) = serve_pulse::write(&self.root, &self.pulse) {
            if !self.warned {
                self.warned = true;
                telemetry::warn(&format!(
                    "klobuk serve: cannot write the pulse {}: {e}",
                    serve_pulse::pulse_path(&self.root).display()
                ));
            }
        }
    }
}

/// The pulse and the state of the loop of the repository at `root`, as of now.
pub fn look_at_loop(root: &Path) -> (Option<Pulse>, LoopState) {
    let pulse = serve_pulse::read(root).ok().flatten();
    // only the pulse of a klobuk without the lock needs the process lookup
    let alive = pulse
        .as_ref()
        .filter(|p| !p.lock && p.stopped_at.is_none())
        .and_then(|p| serve_pulse::pid_alive(p.pid));
    let state = serve_pulse::liveness(root, pulse.as_ref(), time::OffsetDateTime::now_utc(), alive);
    (pulse, state)
}

/// Whether a loop runs on this repository, one that is starting or still waiting for its last gate run
/// included.
pub fn loop_is_up(root: &Path) -> bool {
    serve_pulse::lock_held(root) == Some(true) || look_at_loop(root).1.is_running()
}

/// Why a second loop is refused while another one holds the lock.
fn refusal(pulse: Option<&Pulse>, now: time::OffsetDateTime) -> String {
    let who = match pulse.map(|p| (p, serve_pulse::judge(Some(p), now, None))) {
        Some((p, LoopState::Running { age_s, .. })) => format!(
            " (pid {}, last tick {} ago, started {})",
            p.pid,
            serve_pulse::fmt_age(age_s),
            p.started_at
        ),
        // starting (the pulse is still the previous one) or waiting for its last gate run
        _ => String::new(),
    };
    format!("another `klobuk serve` loop is running on this repo{who}; stop it first: klobuk serve --stop")
}

/// What `klobuk serve --stop` did.
#[derive(Debug, Serialize)]
pub struct StopOutcome {
    /// `false`: no loop ran, so there was nothing to stop.
    pub stop_requested: bool,
    pub pid: Option<u32>,
    pub reason: String,
}

impl StopOutcome {
    pub fn line(&self) -> String {
        match self.pid {
            Some(pid) => format!(
                "stop asked of the loop (pid {pid}): {} — it finishes its step, then exits",
                self.reason
            ),
            None => "no loop is running; nothing to stop".to_string(),
        }
    }
}

/// Asks the running loop to stop for `reason`: the one graceful stop, behind `klobuk serve --stop` and
/// the TUI's stop key. It does not wait for the loop to end.
pub fn request_loop_stop(root: &Path, reason: &str) -> Result<StopOutcome, AppError> {
    let reason = serve_pulse::clean_reason(reason, CLI_STOP_REASON);
    let (pulse, state) = look_at_loop(root);
    let running = pulse.filter(|_| state.is_running());
    let in_transit =
        || AppError::conflict("the loop is just starting or already on its way out; try again in a moment");
    let Some(p) = running else {
        if serve_pulse::lock_held(root) == Some(true) {
            return Err(in_transit());
        }
        return Ok(StopOutcome {
            stop_requested: false,
            pid: None,
            reason,
        });
    };
    // A loop that starts over a crashed one holds the lock before it writes its own pulse: the pulse
    // is still the dead loop's, and a request addressed to its pid would never be read.
    if p.lock && serve_pulse::pid_alive(p.pid) == Some(false) {
        return Err(in_transit());
    }
    if !p.lock {
        return Err(AppError::conflict(format!(
            "the loop (pid {}) was started by an older klobuk and cannot be asked to stop; press Ctrl+C in its terminal",
            p.pid
        )));
    }
    let request = StopRequest {
        pid: p.pid,
        reason: reason.clone(),
    };
    serve_pulse::request_stop(root, &request)
        .map_err(|e| AppError::io(format!("cannot write the stop request: {e}")))?;
    Ok(StopOutcome {
        stop_requested: true,
        pid: Some(p.pid),
        reason,
    })
}

/// The label of the workspace a loop is started in.
pub fn loop_label(root: &Path) -> String {
    let repo = root.file_name().map(|s| s.to_string_lossy().into_owned());
    format!("klobuk loop: {}", repo.unwrap_or_default())
}

/// Starts `klobuk serve --dispatch` in a new workspace of the runtime, never as a child of this process.
/// Refused while a loop is up. Without a runtime there is no other way it is started: the error says
/// what to run by hand.
pub fn start_loop(root: &Path, host: &dyn LoopHost) -> Result<WorkspaceRef, AppError> {
    if loop_is_up(root) {
        let pulse = serve_pulse::read(root).ok().flatten();
        return Err(AppError::conflict(refusal(
            pulse.as_ref(),
            time::OffsetDateTime::now_utc(),
        )));
    }
    let exe = std::env::current_exe()
        .map_err(|e| AppError::io(format!("cannot find the klobuk executable: {e}")))?;
    let exe = exe.to_string_lossy();
    let exe = exe.strip_prefix(r"\\?\").unwrap_or(&exe);
    let unavailable = |e: klobuk_core::RuntimeError| {
        AppError::new(
            ErrorCode::Backend,
            format!("Herdr is not available ({e}); run `{MANUAL_START}` in a separate terminal"),
        )
    };
    let workspace = host
        .open_workspace(&OpenWorkspace {
            cwd: root.to_path_buf(),
            label: loop_label(root),
            env: Vec::new(),
        })
        .map_err(unavailable)?;
    if let Err(e) = host.run_in_pane(&workspace.pane_id, exe, &["serve", "--dispatch"]) {
        // made just above and still empty
        let _ = host.close_workspace(&workspace.workspace_id);
        return Err(unavailable(e));
    }
    Ok(workspace)
}

/// The stop asked of this process, if one is pending.
fn stop_asked(root: &Path) -> Option<String> {
    serve_pulse::read_stop_request(root)
        .filter(|r| r.pid == std::process::id())
        .map(|r| r.reason)
}

/// Sleeps for the tick interval, or until a stop is asked for.
fn sleep_until_stop(root: &Path, interval: Duration) {
    let started = Instant::now();
    while stop_asked(root).is_none() {
        let left = interval.saturating_sub(started.elapsed());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(STOP_POLL));
    }
}

/// The summary of a loop that was asked to stop.
#[derive(Serialize)]
struct Stopped {
    ticks: u64,
    reason: String,
}

/// Carries out a stop: waits for the gate run in flight (keeping the pulse alive meanwhile), records
/// what it decided and writes the reason.
fn stop_gracefully(
    ctx: &Ctx,
    gate: &mut GateSlot,
    hb: &mut Heartbeat,
    ticks: u64,
    reason: String,
    awake: &mut KeepAwake,
) -> Result<Rendered, AppError> {
    hb.stopping(&reason);
    // from here on only the gate run is work
    awake.set(holds_sleep_off(ctx, gate.is_busy(), 0, false));
    if gate.is_busy() {
        telemetry::info("klobuk serve: stop asked for; the gate run in flight finishes first");
        let mut beat = Instant::now();
        let finished = loop {
            if let Some(finished) = gate.take_finished() {
                break finished;
            }
            std::thread::sleep(STOP_POLL);
            if beat.elapsed() >= Duration::from_secs(1) {
                hb.touch();
                awake.set(holds_sleep_off(ctx, true, 0, false));
                beat = Instant::now();
            }
        };
        let recorded =
            Worker::new(ctx).and_then(|w| conclude(ctx, &w, finished, &mut Vec::new(), &mut Vec::new()));
        if let Err(e) = recorded {
            telemetry::error(&format!(
                "klobuk serve: cannot record the gate run: {}",
                e.message
            ));
        }
        // reported by the tick that would have followed; there is none
        let _ = merge::take_cleanup();
    }
    hb.stop(reason.clone());
    serve_pulse::clear_stop_request(&ctx.root);
    let text = format!("serve stopped: {reason} after {ticks} tick(s)");
    // printed when the sender has stopped already
    otlp::forward(Level::Info, None, None, &text);
    Rendered::new(&Stopped { ticks, reason }, text)
}

pub fn run(cli: &Cli, a: &ServeArgs) -> Result<Rendered, AppError> {
    if cli.json && a.log_format == LogFormat::Json {
        return Err(AppError::usage(
            "--log-format json cannot be combined with --json",
        ));
    }
    // before anything that can say something; `--stop` is a command, not the loop
    if !a.stop {
        telemetry::install(a.log_format);
    }
    let mut ctx = Ctx::load(cli)?;
    if a.stop {
        let outcome = request_loop_stop(&ctx.root, a.reason.as_deref().unwrap_or_default())?;
        return Rendered::new(&outcome, outcome.line());
    }
    // the loop, and only the loop, is held back by the usage limits
    ctx.limits_file = limits_path().map(|path| LimitsFile {
        probe: path.parent().and_then(Probe::from_env),
        path,
    });
    let mut reminders = RemindState::new();
    if a.once {
        // before the tick starts anything; the report repeats it and names what it dispatched
        if let Some(u) = check_uncommitted(&ctx) {
            telemetry::warn(&format!("klobuk serve: {}", warning_text(&u, &[])));
        }
        // a running loop owns the position of the log
        let alone = serve_pulse::lock_held(&ctx.root) != Some(true);
        let mut events = follow_events(&ctx, a, alone);
        let mut otlp = Telemetry::new(&ctx.root);
        if alone {
            otlp.follow(&ctx.config);
        }
        worker::close_leftover_workspaces(&ctx, &mut || {})?;
        let t = tick(&ctx, a.dispatch, &mut reminders, None, &mut || {}, &|| false);
        drain(&mut events, &ctx);
        send_gauges(&otlp, &ctx);
        let t = t?;
        if a.log_format == LogFormat::Json {
            // the warning above already listed the uncommitted files; a pause is news to this one tick
            log_report(&t, false, true, true);
            return Rendered::new(&t, "");
        }
        let report = text(&t);
        // printed when the sender has stopped already
        otlp::forward(Level::Info, None, None, &report);
        return Rendered::new(&t, report);
    }
    let (interval, _) = limits(a, &ctx.config);
    // held until this function returns, the wait for a last gate run included
    let lock = serve_pulse::acquire_lock(&ctx.root)
        .map_err(|e| AppError::io(format!("cannot take the lock of the loop: {e}")))?;
    let on_disk = serve_pulse::read(&ctx.root).ok().flatten();
    let now = time::OffsetDateTime::now_utc();
    let Some(_lock) = lock else {
        return Err(AppError::conflict(refusal(on_disk.as_ref(), now)));
    };
    // With the lock in hand the loop behind a pulse that held it is dead. Only a klobuk without the lock
    // can still run next to us, and its pulse is judged by age and process.
    let older = on_disk.as_ref().filter(|p| !p.lock);
    let alive = older
        .filter(|p| p.stopped_at.is_none())
        .and_then(|p| serve_pulse::pid_alive(p.pid));
    takeover_check(older, now, alive).map_err(AppError::conflict)?;
    serve_pulse::clear_stop_request(&ctx.root);
    if on_disk.as_ref().is_some_and(|p| p.stopped_at.is_none()) {
        telemetry::warn(
            "klobuk serve: the previous loop left no stop reason (killed, crashed or restarted); taking over",
        );
    }
    let mode = if a.dispatch {
        ServeMode::Dispatch
    } else {
        ServeMode::Observe
    };
    // Our own pulse goes first: until it is on disk the pulse is the previous loop's, and a stop asked
    // now would be addressed to a dead pid and never read.
    let mut hb = Heartbeat::start(&ctx.root, mode, &ctx.config, a);
    hb.telemetry.follow(&ctx.config);
    // starting the loop is how the owner resumes a pause that `limits.after_reset = "wait"` held; here,
    // so that a refused second loop and a single `--once` tick leave it in place
    ctx.release_hold();
    // asked before the first tick's `brake`, which would hold the pause again from an old reading, and
    // a held pause asks no probe
    ctx.pause();
    telemetry::info(&format!(
        "klobuk serve: every {interval}s{} (Ctrl+C to stop)",
        if a.dispatch { " with dispatch" } else { "" }
    ));
    // what was written while no loop ran goes out first
    hb.events = follow_events(&ctx, a, true);
    drain(&mut hb.events, &ctx);
    // What a stopped serve left mid-way would never be touched again: no gate run is behind it now.
    match merge::recover_orphans(&ctx) {
        Ok(recovered) if !recovered.is_empty() => {
            let ids: Vec<String> = recovered.iter().map(ToString::to_string).collect();
            telemetry::warn(&format!(
                "klobuk serve: {} merge item(s) left in rebasing/gating by an earlier run went back to the queue: {}",
                ids.len(),
                ids.join(", ")
            ));
        }
        Ok(_) => {}
        Err(e) => {
            hb.stop(format!("error: {}", e.message));
            return Err(e);
        }
    }
    if let Err(e) = worker::close_leftover_workspaces(&ctx, &mut || hb.touch()) {
        hb.stop(format!("error: {}", e.message));
        return Err(e);
    }
    // the big warning before any work starts; the ticks repeat it
    let uncommitted = check_uncommitted(&ctx);
    if let Some(u) = &uncommitted {
        telemetry::warn(&format!("klobuk serve: {}", warning_text(u, &[])));
    }
    let mut gate = GateSlot::reporting_to(&ctx.root);
    let result = serve_loop(cli, a, &mut ctx, &mut reminders, &mut gate, &mut hb, uncommitted);
    if let Err(e) = &result {
        if hb.pulse.stopped_at.is_none() {
            hb.stop(format!("error: {}", e.message));
        }
    }
    drain(&mut hb.events, &ctx);
    if let Err(e) = &result {
        // printed when the sender has stopped already
        otlp::forward(Level::Error, None, None, &format!("error: {}", e.message));
    }
    // Whatever ended the loop (an error included), a gate command still running is a child of this
    // process: wait for it so that it does not outlive klobuk. Its result is not concluded here; the item
    // is still `gating`/`verifying` in the store and the next start deals with it like with any other.
    if gate.is_busy() {
        telemetry::info("klobuk serve: waiting for the gate run in flight before it exits");
        let _ = gate.wait_finished();
    }
    hb.telemetry.stop();
    result
}

fn serve_loop(
    cli: &Cli,
    a: &ServeArgs,
    ctx: &mut Ctx,
    reminders: &mut RemindState,
    gate: &mut GateSlot,
    hb: &mut Heartbeat,
    // what the warning before the first tick listed
    mut warned: Option<Uncommitted>,
) -> Result<Rendered, AppError> {
    let mut watch = ConfigWatch::new(ctx);
    let mut ticks: u64 = 0;
    // whether the last tick found the loop paused for the usage limits
    let mut was_paused = false;
    // whether the last tick found the battery too low to start anything
    let mut was_waiting = false;
    // what the last printed notice said the loop waits for; empty while it does not wait
    let mut announced: Vec<(IssueId, WaitKind)> = Vec::new();
    let root = ctx.root.clone();
    let halted = || stop_asked(&root).is_some();
    // released when the loop returns; the system releases it when the process ends in any other way
    let mut awake = KeepAwake::default();
    loop {
        if let Some(reason) = stop_asked(&root) {
            return stop_gracefully(ctx, gate, hb, ticks, reason, &mut awake);
        }
        ticks += 1;
        if let Some(warning) = watch.refresh(ctx) {
            telemetry::warn(&format!("klobuk serve: {warning}"));
        }
        hb.set_limits(&ctx.config, a);
        hb.telemetry.follow(&ctx.config);
        // on a thread of its own: GitHub never holds up a tick
        update_check::look_in_background(ctx.config.updates.check);
        let ticked = tick(
            ctx,
            a.dispatch,
            reminders,
            Some(&mut *gate),
            &mut || {
                hb.touch();
                // a worker start: an agent's work, and it can block for the whole start window
                awake.set(holds_sleep_off(ctx, false, 1, false));
            },
            &halted,
        );
        let mut moved = false;
        let tick_ok = match ticked {
            Ok(t) => {
                moved = frees_work(&t.merge.items, &t.closed_epics);
                // the battery holds back more than a usage pause (gates too), so its line goes first
                hb.set_paused(t.battery_wait.as_deref().or(t.paused.as_deref()));
                let wait_changed = t.battery_wait.is_some() != was_waiting;
                was_waiting = t.battery_wait.is_some();
                let pause_changed = t.paused.is_some() != was_paused;
                was_paused = t.paused.is_some();
                // a file that turns uncommitted while the loop runs is said at once
                let checkout_changed = t.uncommitted.is_some() && t.uncommitted != warned;
                warned = t.uncommitted.clone();
                if a.log_format == LogFormat::Json {
                    drain(&mut hb.events, ctx);
                    log_report(&t, checkout_changed, pause_changed, wait_changed);
                } else if pause_changed
                    || wait_changed
                    || t.limit_notice.is_some()
                    || !t.promoted.is_empty()
                    || !t.closed_epics.is_empty()
                    || !t.watch.transitions.is_empty()
                    || !t.merge.items.is_empty()
                    // a later try of a removal ends in a tick with no merge item
                    || !t.merge.cleanup.cleaned.is_empty()
                    || !t.merge.cleanup.refused.is_empty()
                    || !t.started.is_empty()
                    || !t.start_errors.is_empty()
                    || !t.alerts.is_empty()
                    || !t.reminders.is_empty()
                    || t.gate_event
                {
                    print_ok(cli.json, cli.quiet, &Rendered::new(&t, text(&t))?);
                } else if let Some(u) = t.uncommitted.as_ref().filter(|_| checkout_changed) {
                    // no report to carry it: on stderr, as the warning at start-up
                    telemetry::warn(&format!("klobuk serve: {}", warning_text(u, &[])));
                }
                true
            }
            Err(e) => {
                telemetry::error(&format!("klobuk serve: tick failed: {}", e.message));
                drain(&mut hb.events, ctx);
                false
            }
        };
        hb.beat(ticks);
        send_gauges(&hb.telemetry, ctx);
        follow_keep_awake(ctx, &mut awake, gate.is_busy(), a.dispatch, moved);
        if a.until_done {
            let assessment = assess(ctx, a.dispatch, gate)?;
            if let Some(reason) = decide(
                &assessment,
                ticks,
                hb.pulse.max_ticks,
                tick_ok,
                a.exit_when_waiting,
            ) {
                // before `finish`, which exits the process for `stuck`
                hb.stop(reason.as_str());
                drain(&mut hb.events, ctx);
                return finish(cli, ticks, reason, assessment, &mut hb.telemetry);
            }
            // Going on: when the loop is idle on the owner, say so in the pulse and (once) on stdout.
            let parked: &[OwnerWait] = if assessment.parked_on_owner() {
                &assessment.waits
            } else {
                &[]
            };
            hb.set_waiting(parked);
            let keys = wait_keys(parked);
            if keys != announced {
                if !parked.is_empty() {
                    let notice = WaitingNotice {
                        ticks,
                        waiting: parked.to_vec(),
                    };
                    if a.log_format == LogFormat::Json {
                        log_waiting(&notice);
                    } else {
                        print_ok(
                            cli.json,
                            cli.quiet,
                            &Rendered::new(&notice, notice_text(&notice))?,
                        );
                    }
                }
                announced = keys;
            }
        }
        sleep_until_stop(&root, Duration::from_secs(hb.pulse.interval_s));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gauges_count_the_workers_at_work_and_the_queue_on_its_way() {
        use MergeState as M;
        use RunState as R;
        let runs = [
            R::Starting,
            R::Working,
            R::Finishing,
            R::Verifying,
            R::Blocked,
            R::Succeeded,
        ];
        let queue = [
            M::Queued,
            M::Gating,
            M::Reviewing,
            M::PrOpen,
            M::Failed,
            M::Merged,
        ];
        assert_eq!(work_counts(runs.into_iter(), queue.into_iter()), (4, 4));
    }

    fn id(n: u32) -> IssueId {
        format!("asf-{n}").parse().unwrap()
    }

    fn assessment(open: usize, busy: bool, can_start: bool) -> Assessment {
        Assessment {
            open: (1..=open as u32).map(id).collect(),
            runs: Vec::new(),
            busy,
            gate_busy: false,
            can_start,
            paused: false,
            questions_waiting: 0,
            waits: Vec::new(),
        }
    }

    fn asks(n: u32) -> OwnerWait {
        OwnerWait {
            reply: false,
            issue: id(n),
            kind: WaitKind::Question,
            reason: "which crate?".into(),
        }
    }

    /// A blocked run whose owner has answered waits for the loop to send the answer: work in progress.
    #[test]
    fn a_blocked_run_with_an_answer_on_its_way_keeps_the_loop_busy() {
        use klobuk_core::{NewComment, NewEvent, NewIssue, NewRun, RunPatch, LANE_HUMAN};
        let dir = tempfile::Builder::new()
            .prefix("klobuk-serve-")
            .tempdir()
            .unwrap();
        let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
        store.init_repo("D:/repo", "asf", "main").unwrap();
        let issue = store
            .create_issue(&NewIssue {
                title: "add greeting".into(),
                status: klobuk_core::Status::InProgress,
                ..NewIssue::default()
            })
            .unwrap();
        let run = store
            .create_run(&NewRun {
                issue_id: issue.id.clone(),
                runtime: "fake".into(),
                worktree: ".worktrees/asf-1".into(),
                branch: "feat/asf-1".into(),
                base_sha: "base".into(),
                budget_usd: None,
            })
            .unwrap();
        let blocked = RunPatch {
            state: Some(RunState::Blocked),
            ..RunPatch::default()
        };
        store.update_run(&run.id, &blocked).unwrap();
        let say = |author: &str, kind, reply_to| {
            store
                .add_comment(&NewComment {
                    issue_id: issue.id.clone(),
                    author: author.into(),
                    kind,
                    to_lane: LANE_HUMAN.into(),
                    body: "tea".into(),
                    reply_to,
                })
                .unwrap()
        };
        let asked = say("agent:asf-1", klobuk_core::CommentType::Question, None);
        store
            .append_event(&NewEvent {
                kind: klobuk_core::run::OWNER_WAIT.into(),
                issue_id: Some(issue.id.clone()),
                run_id: Some(run.id.clone()),
                actor: None,
                payload: serde_json::json!({ "comment_id": asked.id }),
            })
            .unwrap();
        say(LANE_HUMAN, klobuk_core::CommentType::Answer, Some(asked.id));
        let ctx = Ctx {
            root: dir.path().to_path_buf(),
            config: klobuk_core::Config::default(),
            store,
            lane: LANE_HUMAN.into(),
            limits_file: None,
        };
        let a = assess(&ctx, false, &GateSlot::reporting_to(&ctx.root)).unwrap();
        assert!(a.waits.is_empty(), "nothing waits for the owner");
        assert!(a.busy);
        assert_eq!(decide_waiting(&a, 1, None, true), None);
    }

    /// A working agent counts, one that asked the owner and waits in its session does not.
    #[test]
    fn only_runs_that_do_not_wait_for_the_owner_are_agents_at_work() {
        use klobuk_core::{NewComment, NewIssue, NewRun, RunPatch, LANE_HUMAN};
        let dir = tempfile::Builder::new()
            .prefix("klobuk-serve-")
            .tempdir()
            .unwrap();
        let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
        store.init_repo("D:/repo", "asf", "main").unwrap();
        let issue = store
            .create_issue(&NewIssue {
                title: "add greeting".into(),
                status: klobuk_core::Status::InProgress,
                ..NewIssue::default()
            })
            .unwrap();
        let run = store
            .create_run(&NewRun {
                issue_id: issue.id.clone(),
                runtime: "fake".into(),
                worktree: ".worktrees/asf-1".into(),
                branch: "feat/asf-1".into(),
                base_sha: "base".into(),
                budget_usd: None,
            })
            .unwrap();
        let working = RunPatch {
            state: Some(RunState::Working),
            ..RunPatch::default()
        };
        store.update_run(&run.id, &working).unwrap();
        let ctx = Ctx {
            root: dir.path().to_path_buf(),
            config: klobuk_core::Config::default(),
            store,
            lane: LANE_HUMAN.into(),
            limits_file: None,
        };
        assert_eq!(agents_at_work(&ctx).unwrap(), 1);
        let asked = ctx
            .store
            .add_comment(&NewComment {
                issue_id: issue.id.clone(),
                author: "agent:asf-1".into(),
                kind: klobuk_core::CommentType::Question,
                to_lane: LANE_HUMAN.into(),
                body: "tea or coffee?".into(),
                reply_to: None,
            })
            .unwrap();
        // what the hook records when the worker's question dialog opens
        ctx.store
            .append_event(&klobuk_core::NewEvent {
                kind: klobuk_core::run::DIALOG_ASKED.into(),
                issue_id: Some(issue.id.clone()),
                run_id: Some(run.id.clone()),
                actor: Some("hook".into()),
                payload: serde_json::json!({
                    "tool_use_id": "t",
                    "questions": [{ "id": asked.id, "text": asked.body }],
                }),
            })
            .unwrap();
        assert_eq!(agents_at_work(&ctx).unwrap(), 0);

        // closed with Esc, and the worker went on: the question stays open, the agent works
        ctx.store
            .append_event(&klobuk_core::NewEvent {
                kind: klobuk_core::run::DIALOG_CLOSED.into(),
                issue_id: Some(issue.id.clone()),
                run_id: Some(run.id.clone()),
                actor: Some("hook".into()),
                payload: serde_json::json!({ "ids": [asked.id], "interrupted": true }),
            })
            .unwrap();
        assert_eq!(agents_at_work(&ctx).unwrap(), 1);

        // a permission request holds the run that asked for it, and no later one
        ctx.store.request_permission(&run.id, "Bash", "{}").unwrap();
        assert_eq!(agents_at_work(&ctx).unwrap(), 0);
        let aborted = RunPatch {
            state: Some(RunState::Aborted),
            ..RunPatch::default()
        };
        ctx.store.update_run(&run.id, &aborted).unwrap();
        let again = ctx
            .store
            .create_run(&NewRun {
                issue_id: issue.id.clone(),
                runtime: "fake".into(),
                worktree: ".worktrees/asf-1".into(),
                branch: "feat/asf-1".into(),
                base_sha: "base".into(),
                budget_usd: None,
            })
            .unwrap();
        ctx.store.update_run(&again.id, &working).unwrap();
        assert_eq!(agents_at_work(&ctx).unwrap(), 1);
    }

    /// A verification is the loop's own move: it starts it in its next tick, or after the 5-hour reset.
    #[test]
    fn a_run_left_to_be_verified_is_work_for_the_loop() {
        use klobuk_core::{NewIssue, NewRun, RunPatch, LANE_HUMAN};
        let dir = tempfile::Builder::new()
            .prefix("klobuk-serve-")
            .tempdir()
            .unwrap();
        let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
        store.init_repo("D:/repo", "asf", "main").unwrap();
        let issue = store
            .create_issue(&NewIssue {
                title: "add greeting".into(),
                status: klobuk_core::Status::InReview,
                ..NewIssue::default()
            })
            .unwrap();
        let run = store
            .create_run(&NewRun {
                issue_id: issue.id,
                runtime: "fake".into(),
                worktree: ".worktrees/asf-1".into(),
                branch: "feat/asf-1".into(),
                base_sha: "base".into(),
                budget_usd: None,
            })
            .unwrap();
        let verifying = RunPatch {
            state: Some(RunState::Verifying),
            ..RunPatch::default()
        };
        store.update_run(&run.id, &verifying).unwrap();
        let mut ctx = Ctx {
            root: dir.path().to_path_buf(),
            config: klobuk_core::Config::default(),
            store,
            lane: LANE_HUMAN.into(),
            limits_file: None,
        };
        assert!(next_tick_work(&ctx, false, false).unwrap());
        pause_for(&mut ctx, dir.path(), klobuk_core::limits::WindowKind::FiveHour);
        assert!(next_tick_work(&ctx, false, false).unwrap());
        pause_for(&mut ctx, dir.path(), klobuk_core::limits::WindowKind::Weekly);
        assert!(!next_tick_work(&ctx, false, false).unwrap());
    }

    /// The merge queue uses no account usage, so it goes on through any pause.
    #[test]
    fn a_queued_item_is_work_in_a_weekly_pause_too() {
        use klobuk_core::{NewIssue, LANE_HUMAN};
        let dir = tempfile::Builder::new()
            .prefix("klobuk-serve-")
            .tempdir()
            .unwrap();
        let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
        store.init_repo("D:/repo", "asf", "main").unwrap();
        let issue = store
            .create_issue(&NewIssue {
                title: "add greeting".into(),
                status: klobuk_core::Status::InReview,
                ..NewIssue::default()
            })
            .unwrap();
        store.enqueue_merge(&issue.id, None, "feat/asf-1").unwrap();
        let mut config = klobuk_core::Config::default();
        config.review.max_rounds = 0; // no reviewer is needed to move this item
        let mut ctx = Ctx {
            root: dir.path().to_path_buf(),
            config,
            store,
            lane: LANE_HUMAN.into(),
            limits_file: None,
        };
        pause_for(&mut ctx, dir.path(), klobuk_core::limits::WindowKind::Weekly);
        assert!(next_tick_work(&ctx, false, false).unwrap());
    }

    /// Pauses the loop of `ctx` with a used-up `window`, read from a file of its own in `dir`.
    fn pause_for(ctx: &mut Ctx, dir: &std::path::Path, window: klobuk_core::limits::WindowKind) {
        use klobuk_core::limits::{Reading, Source, Window};
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let path = dir.join(format!("limits-{window:?}.json"));
        let mut used_up = Reading::default();
        used_up.set(
            window,
            Window {
                used_percentage: 100.0,
                resets_at: now + 3600,
                observed_at: now,
                source: Source::Session,
            },
        );
        crate::ctx::record_limits(&path, used_up).unwrap();
        ctx.limits_file = Some(LimitsFile { path, probe: None });
    }

    /// An epic is closed after the tick promoted: its dependents are promoted only by the next one.
    #[test]
    fn a_tick_that_merged_or_closed_an_epic_left_work_for_the_next_one() {
        let epic: IssueId = "asf-7".parse().unwrap();
        assert!(!frees_work(&[], &[]));
        assert!(frees_work(&[], &[epic]));

        let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
        store.init_repo("D:/repo", "asf", "main").unwrap();
        let issue = store
            .create_issue(&klobuk_core::NewIssue {
                title: "add greeting".into(),
                ..klobuk_core::NewIssue::default()
            })
            .unwrap();
        let mut item = store.enqueue_merge(&issue.id, None, "feat/asf-1").unwrap();
        assert!(!frees_work(std::slice::from_ref(&item), &[]), "queued");
        item.state = MergeState::Merged;
        assert!(frees_work(&[item], &[]), "merged");
    }

    /// A ready task is started by the next tick, or by the one after the 5-hour window reset.
    #[test]
    fn a_ready_task_is_work_for_a_dispatching_loop_in_a_five_hour_pause_too() {
        use klobuk_core::limits::{Reading, Source, Window, WindowKind};
        use klobuk_core::{NewIssue, LANE_HUMAN};
        let dir = tempfile::Builder::new()
            .prefix("klobuk-serve-")
            .tempdir()
            .unwrap();
        let git = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(git.success());
        let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
        store.init_repo("D:/repo", "asf", "main").unwrap();
        store
            .create_issue(&NewIssue {
                title: "add greeting".into(),
                status: klobuk_core::Status::Ready,
                file_scope: vec!["src/**".into()],
                ..NewIssue::default()
            })
            .unwrap();
        let mut ctx = Ctx {
            root: dir.path().to_path_buf(),
            config: klobuk_core::Config::default(),
            store,
            lane: LANE_HUMAN.into(),
            limits_file: None,
        };
        assert!(
            next_tick_work(&ctx, true, false).unwrap(),
            "the next tick starts it"
        );
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let path = dir.path().join("limits.json");
        let mut used_up = Reading::default();
        used_up.set(
            WindowKind::FiveHour,
            Window {
                used_percentage: 100.0,
                resets_at: now + 3600,
                observed_at: now,
                source: Source::Session,
            },
        );
        crate::ctx::record_limits(&path, used_up).unwrap();
        ctx.limits_file = Some(LimitsFile { path, probe: None });
        assert!(next_tick_work(&ctx, true, false).unwrap());
        assert!(
            !next_tick_work(&ctx, false, false).unwrap(),
            "it never starts a worker"
        );
    }

    /// What a merge frees starts only in the next tick, and a queued item goes on by itself.
    #[test]
    fn the_loop_has_work_for_its_next_tick_after_a_merge_and_with_a_queued_item() {
        use klobuk_core::{MergePatch, NewIssue, LANE_HUMAN};
        let dir = tempfile::Builder::new()
            .prefix("klobuk-serve-")
            .tempdir()
            .unwrap();
        let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
        store.init_repo("D:/repo", "asf", "main").unwrap();
        let issue = store
            .create_issue(&NewIssue {
                title: "add greeting".into(),
                status: klobuk_core::Status::InReview,
                ..NewIssue::default()
            })
            .unwrap();
        let ctx = Ctx {
            root: dir.path().to_path_buf(),
            config: klobuk_core::Config::default(),
            store,
            lane: LANE_HUMAN.into(),
            limits_file: None,
        };
        assert!(!next_tick_work(&ctx, false, false).unwrap());
        assert!(next_tick_work(&ctx, true, true).unwrap(), "just merged");
        assert!(!next_tick_work(&ctx, false, true).unwrap(), "it starts nothing");
        let item = ctx.store.enqueue_merge(&issue.id, None, "feat/asf-1").unwrap();
        assert!(next_tick_work(&ctx, false, false).unwrap(), "queued");
        let patch = MergePatch {
            state: Some(MergeState::PrOpen),
            ..MergePatch::default()
        };
        ctx.store.update_merge(item.id, &patch).unwrap();
        assert!(!next_tick_work(&ctx, false, false).unwrap(), "waits on GitHub");
    }

    /// The next tick starts another reviewer by itself: the loop is not stuck.
    #[test]
    fn a_reviewer_that_did_not_start_keeps_the_loop_busy() {
        use klobuk_core::{MergePatch, NewIssue, LANE_HUMAN};
        let dir = tempfile::Builder::new()
            .prefix("klobuk-serve-")
            .tempdir()
            .unwrap();
        let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
        store.init_repo("D:/repo", "asf", "main").unwrap();
        let issue = store
            .create_issue(&NewIssue {
                title: "add greeting".into(),
                status: klobuk_core::Status::InReview,
                ..NewIssue::default()
            })
            .unwrap();
        let item = store.enqueue_merge(&issue.id, None, "feat/asf-1").unwrap();
        let patch = MergePatch {
            state: Some(MergeState::Reviewing),
            last_error: Some(Some("cannot start the reviewer: no pane".into())),
            ..MergePatch::default()
        };
        store.update_merge(item.id, &patch).unwrap();
        let ctx = Ctx {
            root: dir.path().to_path_buf(),
            config: klobuk_core::Config::default(),
            store,
            lane: LANE_HUMAN.into(),
            limits_file: None,
        };
        assert!(
            assess(&ctx, false, &GateSlot::reporting_to(&ctx.root))
                .unwrap()
                .busy
        );
    }

    /// A loop with a floor of 30 percent, on the battery at `percent` or on the charger.
    fn power(on_battery: bool, percent: u8) {
        crate::keep_awake::fake_power(crate::keep_awake::Power {
            on_battery,
            percent: Some(percent),
        });
    }

    /// A repository with one ready task and one queued merge item of another.
    fn floor_fixture(dir: &std::path::Path) -> (Ctx, IssueId) {
        use klobuk_core::{NewIssue, LANE_HUMAN};
        let git = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(git.success());
        let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
        store.init_repo("D:/repo", "asf", "main").unwrap();
        let task = |title: &str, status| {
            store
                .create_issue(&NewIssue {
                    title: title.into(),
                    status,
                    file_scope: vec![format!("{title}/**")],
                    ..NewIssue::default()
                })
                .unwrap()
                .id
        };
        task("greeting", klobuk_core::Status::Ready);
        let queued = task("farewell", klobuk_core::Status::InReview);
        store.enqueue_merge(&queued, None, "feat/farewell").unwrap();
        let mut config = klobuk_core::Config::default();
        config.worker.runtime = "fake".into();
        config.serve.min_battery_percent = 30;
        let ctx = Ctx {
            root: dir.to_path_buf(),
            config,
            store,
            lane: LANE_HUMAN.into(),
            limits_file: None,
        };
        (ctx, queued)
    }

    fn one_tick(ctx: &Ctx, slot: Option<&mut GateSlot>) -> TickReport {
        tick(ctx, true, &mut RemindState::new(), slot, &mut || {}, &|| false).unwrap()
    }

    #[test]
    fn on_a_low_battery_a_tick_starts_nothing_and_says_why_until_the_charger_is_back() {
        for background in [true, false] {
            let dir = tempfile::Builder::new()
                .prefix("klobuk-serve-")
                .tempdir()
                .unwrap();
            let (ctx, queued) = floor_fixture(dir.path());
            let mut slot = background.then(|| GateSlot::reporting_to(&ctx.root));
            let queued_state = |ctx: &Ctx| ctx.store.merge_queue().unwrap()[0].state;

            power(true, 12);
            let held = one_tick(&ctx, slot.as_mut());
            assert!(
                held.started.is_empty() && held.start_errors.is_empty(),
                "no worker"
            );
            assert_eq!(queued_state(&ctx), MergeState::Queued, "no gate and no review");
            assert!(!ctx.may_start_session().unwrap());
            let why = "waiting for the charger: battery at 12%, below serve.min_battery_percent = 30";
            assert_eq!(held.battery_wait.as_deref(), Some(why));
            assert!(text(&held).contains(why), "{}", text(&held));

            power(false, 12);
            let back = one_tick(&ctx, slot.as_mut());
            assert_eq!(back.battery_wait, None);
            assert!(
                !back.started.is_empty() || !back.start_errors.is_empty(),
                "the ready task is tried ({queued})"
            );
            assert_ne!(queued_state(&ctx), MergeState::Queued, "the queue goes on");
        }
    }

    #[test]
    fn a_loop_that_waits_for_the_charger_is_not_stuck() {
        let dir = tempfile::Builder::new()
            .prefix("klobuk-serve-")
            .tempdir()
            .unwrap();
        let (ctx, _) = floor_fixture(dir.path());
        let gate = GateSlot::reporting_to(&ctx.root);
        crate::keep_awake::guard_battery(30);
        power(true, 12);
        // without --dispatch a ready task and nothing running is otherwise a dead end
        let item = ctx.store.merge_queue().unwrap()[0].id;
        let parked = klobuk_core::MergePatch {
            state: Some(MergeState::Failed),
            ..klobuk_core::MergePatch::default()
        };
        ctx.store.update_merge(item, &parked).unwrap();
        let held = assess(&ctx, false, &gate).unwrap();
        assert!(held.paused);
        assert_eq!(decide(&held, 5, None, true, true), None);
        power(false, 12);
        // the next tick starts from a clean sheet
        crate::keep_awake::guard_battery(30);
        let back = assess(&ctx, false, &gate).unwrap();
        assert_eq!(decide(&back, 5, None, true, true), Some(StopReason::Stuck));
    }

    /// The charger is connected after the tick has held a reviewer back: the tick still waited.
    #[test]
    fn a_held_review_is_not_a_dead_end_when_the_charger_is_connected_after_the_tick() {
        let dir = tempfile::Builder::new()
            .prefix("klobuk-serve-")
            .tempdir()
            .unwrap();
        let (mut ctx, queued) = floor_fixture(dir.path());
        ctx.config.review.required = true;
        let item = ctx.store.merge_queue().unwrap()[0].id;
        let reviewing = klobuk_core::MergePatch {
            state: Some(MergeState::Reviewing),
            ..klobuk_core::MergePatch::default()
        };
        ctx.store.update_merge(item, &reviewing).unwrap();
        ctx.store
            .append_event(&klobuk_core::NewEvent {
                kind: "merge.review_held".into(),
                issue_id: Some(queued),
                run_id: None,
                actor: None,
                payload: serde_json::json!({ "after_comment": 0, "round": 1 }),
            })
            .unwrap();
        let mut slot = GateSlot::reporting_to(&ctx.root);
        let mut tick = || {
            tick(
                &ctx,
                false,
                &mut RemindState::new(),
                Some(&mut slot),
                &mut || {},
                &|| false,
            )
            .unwrap()
        };

        power(true, 12);
        tick();
        power(false, 12);
        let after = assess(&ctx, false, &GateSlot::reporting_to(&ctx.root)).unwrap();
        assert_eq!(decide(&after, 1, None, true, true), None);
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// A branch in its worktree whose reviewer approved it, with a gate that checks main after a merge.
    fn approved_fixture(dir: &std::path::Path) -> Ctx {
        use klobuk_core::{MergePatch, NewComment, NewIssue, NewRun, LANE_HUMAN};
        git(dir, &["init", "--quiet", "-b", "main"]);
        std::fs::write(dir.join("readme.txt"), "one").unwrap();
        git(dir, &["add", "readme.txt"]);
        git(dir, &["commit", "--quiet", "-m", "chore: start"]);
        git(
            dir,
            &[
                "worktree",
                "add",
                "--quiet",
                ".worktrees/asf-1",
                "-b",
                "feat/asf-1",
            ],
        );
        let wt = dir.join(".worktrees/asf-1");
        std::fs::write(wt.join("greeting.txt"), "hello").unwrap();
        git(&wt, &["add", "greeting.txt"]);
        git(&wt, &["commit", "--quiet", "-m", "feat: greet"]);
        let config = klobuk_core::Config::from_toml(
            "[worker]\nruntime = \"fake\"\n[serve]\nmin_battery_percent = 30\n[merge]\n\
             verify_main_after = true\n[review]\nrequired = true\n[[gate]]\nname = \"ok\"\n\
             cmd = [\"git\", \"--version\"]\n",
        )
        .unwrap();
        let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
        store.init_repo("D:/repo", "asf", "main").unwrap();
        let task = |title: &str, kind, parent| {
            store
                .create_issue(&NewIssue {
                    title: title.into(),
                    status: klobuk_core::Status::InReview,
                    kind,
                    parent_id: parent,
                    ..NewIssue::default()
                })
                .unwrap()
                .id
        };
        let issue = task("add greeting", IssueType::Task, None);
        let review = task("review", IssueType::Review, Some(issue.clone()));
        let run = store
            .create_run(&NewRun {
                issue_id: issue.clone(),
                runtime: "fake".into(),
                worktree: ".worktrees/asf-1".into(),
                branch: "feat/asf-1".into(),
                base_sha: git(dir, &["rev-parse", "main"]),
                budget_usd: None,
            })
            .unwrap();
        let done = klobuk_core::RunPatch {
            state: Some(RunState::Succeeded),
            ..klobuk_core::RunPatch::default()
        };
        store.update_run(&run.id, &done).unwrap();
        let item = store.enqueue_merge(&issue, Some(&run.id), "feat/asf-1").unwrap();
        let reviewing = MergePatch {
            state: Some(MergeState::Reviewing),
            head_sha: Some(git(&wt, &["rev-parse", "HEAD"])),
            rebased_onto: Some(git(dir, &["rev-parse", "main"])),
            ..MergePatch::default()
        };
        store.update_merge(item.id, &reviewing).unwrap();
        store
            .add_comment(&NewComment {
                issue_id: issue,
                author: format!("agent:{review}"),
                kind: klobuk_core::CommentType::Decision,
                to_lane: LANE_HUMAN.into(),
                body: "approve".into(),
                reply_to: None,
            })
            .unwrap();
        Ctx {
            root: dir.to_path_buf(),
            config,
            store,
            lane: LANE_HUMAN.into(),
            limits_file: None,
        }
    }

    /// Only the loop can run a check of main left for later, so nothing that would owe one is merged
    /// while the battery holds the gates back.
    #[test]
    fn on_a_low_battery_nothing_is_merged_that_would_owe_a_check_of_main() {
        for background in [false, true] {
            let dir = tempfile::Builder::new()
                .prefix("klobuk-serve-")
                .tempdir()
                .unwrap();
            let ctx = approved_fixture(dir.path());
            let mut slot = background.then(|| GateSlot::reporting_to(&ctx.root));
            let state = |ctx: &Ctx| ctx.store.merge_queue().unwrap()[0].state;

            power(true, 12);
            one_tick(&ctx, slot.as_mut());
            assert_eq!(state(&ctx), MergeState::Reviewing);
            assert!(!merge::main_check_owed(&ctx).unwrap());

            power(false, 12);
            one_tick(&ctx, slot.as_mut());
            if let Some(slot) = slot.as_mut() {
                // the check runs on the slot; the next tick concludes it
                if slot.is_busy() {
                    let finished = slot.wait_finished().unwrap();
                    let worker = Worker::new(&ctx).unwrap();
                    conclude(&ctx, &worker, finished, &mut Vec::new(), &mut Vec::new()).unwrap();
                }
            }
            assert_eq!(state(&ctx), MergeState::Merged);
            assert!(!merge::main_check_owed(&ctx).unwrap(), "main was checked");
        }
    }

    /// `decide` as the loop runs by default (it waits for the owner).
    fn decide_waiting(
        a: &Assessment,
        ticks: u64,
        max_ticks: Option<u64>,
        tick_ok: bool,
    ) -> Option<StopReason> {
        decide(a, ticks, max_ticks, tick_ok, false)
    }

    #[test]
    fn a_flag_wins_over_the_config_and_the_config_over_the_default() {
        let mut cfg = klobuk_core::Config::default();
        let args = |interval, max_ticks| ServeArgs {
            log_format: LogFormat::Text,
            interval,
            once: false,
            dispatch: false,
            until_done: true,
            max_ticks,
            exit_when_waiting: false,
            stop: false,
            reason: None,
        };
        assert_eq!(limits(&args(None, None), &cfg), (10, None));
        cfg.serve.interval_s = 3;
        cfg.serve.max_ticks = Some(600);
        assert_eq!(limits(&args(None, None), &cfg), (3, Some(600)));
        assert_eq!(limits(&args(Some(7), Some(2)), &cfg), (7, Some(2)));
    }

    fn pulse_at(last_tick: &str, interval: u64) -> Pulse {
        Pulse::start(ServeMode::Dispatch, interval, None, last_tick)
    }

    #[test]
    fn a_second_loop_is_refused_only_while_the_first_one_is_fresh_and_alive() {
        use time::format_description::well_known::Rfc3339;
        let now = time::OffsetDateTime::parse("2026-11-11T20:00:00Z", &Rfc3339).unwrap();
        let fresh = pulse_at("2026-11-11T19:59:55Z", 10);
        let stale = pulse_at("2026-11-11T19:00:00Z", 10);
        let msg = takeover_check(Some(&fresh), now, Some(true)).unwrap_err();
        assert!(
            msg.contains("another `klobuk serve` loop") && msg.contains("5 s"),
            "{msg}"
        );
        assert!(
            takeover_check(Some(&fresh), now, None).is_err(),
            "unknown liveness: age decides"
        );
        assert!(
            takeover_check(Some(&fresh), now, Some(false)).is_ok(),
            "dead pid is taken over"
        );
        assert!(
            takeover_check(Some(&stale), now, Some(true)).is_ok(),
            "a stale pulse is taken over"
        );
        assert!(takeover_check(None, now, None).is_ok());
        // the "silent for N s" figure is the limit `judge` applies, not a second computation
        let mut slow = fresh.clone();
        slow.start_timeout_s = 200;
        let msg = takeover_check(Some(&slow), now, Some(true)).unwrap_err();
        assert!(
            msg.contains(&format!("{} s", serve_pulse::stale_after_s(&slow))),
            "{msg}"
        );
        let mut stopped = fresh.clone();
        stopped.stop("all_done", "2026-11-11T19:59:59Z");
        assert!(
            takeover_check(Some(&stopped), now, Some(true)).is_ok(),
            "a clean stop is free"
        );
    }

    /// A process id that existed a moment ago and is gone.
    fn dead_pid() -> u32 {
        let mut command = if cfg!(windows) {
            let mut c = std::process::Command::new("cmd");
            c.args(["/C", "exit 0"]);
            c
        } else {
            std::process::Command::new("true")
        };
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[test]
    fn a_stop_asked_while_a_loop_starts_over_a_crashed_one_is_not_reported_as_accepted() {
        // The new loop holds the lock, but the pulse on disk is still the crashed loop's: lock true, no
        // stop, fresh, and a pid nobody answers to. A request addressed to that pid would never be read.
        let dir = tempfile::tempdir().unwrap();
        let mut crashed = pulse_at(&now_rfc3339(), 10);
        crashed.lock = true;
        crashed.pid = dead_pid();
        serve_pulse::write(dir.path(), &crashed).unwrap();
        let _starting = serve_pulse::acquire_lock(dir.path()).unwrap().expect("free");

        let err = request_loop_stop(dir.path(), "too late").unwrap_err();
        assert!(err.message.contains("just starting"), "{}", err.message);
        assert!(
            serve_pulse::read_stop_request(dir.path()).is_none(),
            "nothing is written for a loop that will not read it"
        );

        // the same pulse with a live pid is the loop's own: the request goes to it
        let mut own = crashed.clone();
        own.pid = std::process::id();
        serve_pulse::write(dir.path(), &own).unwrap();
        let outcome = request_loop_stop(dir.path(), "too late").unwrap();
        assert!(outcome.stop_requested, "{outcome:?}");
        assert_eq!(outcome.pid, Some(std::process::id()));
    }

    #[test]
    fn the_pulse_is_refreshed_around_every_worker_start() {
        // a start blocks for up to the start window, a batch of them for much longer than one beat
        let log = std::cell::RefCell::new(Vec::<String>::new());
        let (started, errors) = start_slots(
            vec![id(1), id(2)],
            &mut || log.borrow_mut().push("beat".into()),
            || true,
            |i| {
                log.borrow_mut().push(format!("start {i}"));
                if *i == id(2) {
                    Err(AppError::conflict("no room"))
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(started, vec![id(1)]);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0]["issue"], "asf-2");
        assert_eq!(
            *log.borrow(),
            ["beat", "start asf-1", "beat", "beat", "start asf-2", "beat"],
            "a beat before and after each start, a failed one included"
        );
    }

    #[test]
    fn the_waiting_line_is_silent_at_zero() {
        assert_eq!(waiting_line(0), "");
        assert_eq!(waiting_line(3), "\n3 waiting for you");
    }

    #[test]
    fn no_open_issue_is_all_done_even_at_the_tick_limit() {
        let a = assessment(0, false, false);
        assert_eq!(decide_waiting(&a, 1, None, true), Some(StopReason::AllDone));
        assert_eq!(decide_waiting(&a, 3, Some(3), true), Some(StopReason::AllDone));
    }

    #[test]
    fn a_gate_run_in_flight_is_not_all_done_even_with_nothing_open() {
        let a = Assessment {
            gate_busy: true,
            busy: true,
            ..assessment(0, false, false)
        };
        assert_eq!(
            decide_waiting(&a, 1, None, true),
            None,
            "stopping would kill the gate run"
        );
        assert_eq!(
            decide_waiting(&a, 4, Some(4), true),
            None,
            "not even the tick limit ends the loop under a gate run: its process would outlive klobuk"
        );
        let over = Assessment {
            gate_busy: false,
            busy: false,
            ..assessment(1, false, true)
        };
        assert_eq!(
            decide_waiting(&over, 5, Some(4), true),
            Some(StopReason::MaxTicks),
            "once the run is concluded the limit applies"
        );
    }

    #[test]
    fn idle_without_a_slot_and_nobody_to_wait_for_is_stuck_after_one_tick() {
        let a = assessment(2, false, false);
        for exit_when_waiting in [false, true] {
            assert_eq!(
                decide(&a, 1, None, true, exit_when_waiting),
                Some(StopReason::Stuck)
            );
            assert_eq!(
                decide(&a, 5, Some(5), true, exit_when_waiting),
                Some(StopReason::Stuck)
            );
        }
    }

    #[test]
    fn idle_with_something_that_waits_for_the_owner_goes_on_unless_told_to_exit() {
        let a = Assessment {
            waits: vec![asks(1)],
            ..assessment(2, false, false)
        };
        assert!(a.parked_on_owner());
        assert_eq!(decide(&a, 1, None, true, false), None, "waiting is the default");
        assert_eq!(decide(&a, 99, None, true, false), None);
        assert_eq!(
            decide(&a, 3, Some(3), true, false),
            Some(StopReason::MaxTicks),
            "--max-ticks ends a waiting loop"
        );
        assert_eq!(
            decide(&a, 1, None, true, true),
            Some(StopReason::Stuck),
            "--exit-when-waiting"
        );
        // the answer arrives: the question is gone and the loop is at a dead end again
        let answered = Assessment {
            waits: Vec::new(),
            ..a.clone()
        };
        assert_eq!(decide(&answered, 2, None, true, false), Some(StopReason::Stuck));
    }

    #[test]
    fn a_paused_loop_is_never_stuck_but_the_tick_limit_still_ends_it() {
        for exit_when_waiting in [false, true] {
            let a = Assessment {
                paused: true,
                ..assessment(2, false, false)
            };
            assert_eq!(decide(&a, 99, None, true, exit_when_waiting), None);
            assert_eq!(
                decide(&a, 3, Some(3), true, exit_when_waiting),
                Some(StopReason::MaxTicks)
            );
        }
    }

    #[test]
    fn a_start_that_is_no_longer_allowed_ends_the_batch() {
        let allowed = std::cell::Cell::new(1);
        let (started, errors) = start_slots(
            vec![id(1), id(2), id(3)],
            &mut || {},
            || allowed.replace(0) > 0,
            |_| Ok(()),
        );
        assert_eq!((started, errors.len()), (vec![id(1)], 0));
    }

    #[test]
    fn a_wait_is_not_a_park_while_work_runs_or_can_start() {
        for (busy, can_start) in [(true, false), (false, true)] {
            let a = Assessment {
                waits: vec![asks(1)],
                ..assessment(2, busy, can_start)
            };
            assert!(!a.parked_on_owner(), "busy={busy} can_start={can_start}");
        }
    }

    #[test]
    fn busy_or_plannable_work_keeps_going_until_the_limit() {
        for a in [assessment(1, true, false), assessment(1, false, true)] {
            assert_eq!(decide_waiting(&a, 1, None, true), None);
            assert_eq!(decide_waiting(&a, 1, Some(2), true), None);
            assert_eq!(decide_waiting(&a, 2, Some(2), true), Some(StopReason::MaxTicks));
        }
    }

    #[test]
    fn a_failed_tick_is_never_stuck_but_still_counts_towards_the_limit() {
        let a = assessment(1, false, false);
        assert_eq!(decide_waiting(&a, 1, Some(3), false), None);
        assert_eq!(decide_waiting(&a, 3, Some(3), false), Some(StopReason::MaxTicks));
    }

    #[test]
    fn the_notice_says_the_loop_is_alive_and_lists_what_it_waits_for() {
        let n = WaitingNotice {
            ticks: 4,
            waiting: vec![asks(7)],
        };
        assert_eq!(
            notice_text(&n),
            "serve is alive and waiting for you (tick 4): nothing runs, it goes on when you answer\n\
             waits for you: asf-7: question — which crate?"
        );
        // a new reason on the same issue and kind is not news, a new issue is
        let same = [OwnerWait {
            reply: false,
            reason: "another text".into(),
            ..asks(7)
        }];
        assert_eq!(wait_keys(&same), wait_keys(&n.waiting));
        assert_ne!(wait_keys(&[asks(8)]), wait_keys(&n.waiting));
    }

    #[test]
    fn every_kind_that_the_owner_can_resolve_has_words() {
        for kind in [
            WaitKind::Question,
            WaitKind::RunBlocked,
            WaitKind::RunStalled,
            WaitKind::RunOverBudget,
            WaitKind::RunFailed,
            WaitKind::IssueBlocked,
            WaitKind::MergeFailed,
            WaitKind::MergeBlocked,
        ] {
            let w = OwnerWait {
                reply: false,
                issue: id(7),
                kind,
                reason: String::new(),
            };
            assert!(w.line().starts_with("asf-7: ") && !w.what().is_empty(), "{kind}");
        }
        assert_eq!(asks(7).line(), "asf-7: question — which crate?");
    }

    #[test]
    fn busy_states_follow_the_spec() {
        for s in RunState::ALL {
            let expect = matches!(
                s,
                RunState::Starting | RunState::Working | RunState::Finishing | RunState::Verifying
            );
            assert_eq!(run_is_busy(*s), expect, "{s}");
        }
        for s in MergeState::ALL {
            let expect = matches!(
                s,
                MergeState::Queued
                    | MergeState::Rebasing
                    | MergeState::Gating
                    | MergeState::Merging
                    | MergeState::PrOpen
            );
            assert_eq!(merge_is_busy(*s), expect, "{s}");
        }
    }

    #[test]
    fn a_stopped_worker_is_listed_with_the_way_to_reply() {
        let w = OwnerWait {
            issue: id(3),
            kind: WaitKind::RunBlocked,
            reason: "ffmpeg is missing".into(),
            reply: true,
        };
        assert_eq!(
            w.line(),
            "asf-3: waits for your reply — ffmpeg is missing (`klobuk run reply asf-3 \"<text>\"`; the worker goes on after it)"
        );
    }
}
