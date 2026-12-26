//! Everything the TUI shows, loaded in one pass, plus the pure helpers the views share (display-width
//! truncation, ages, money, list navigation). No view does any IO: what it needs is in the [`Snapshot`],
//! and what the snapshot cannot hold (the comments of one issue, the screen of one pane) arrives
//! through an `Action` the event loop executes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use klobuk_core::brief::{parse_verdict, Verdict};
use klobuk_core::config::GateWhen;
use klobuk_core::config_edit::{editable_keys, lookup};
use klobuk_core::limits::{Reading, Window, WindowKind};
pub use klobuk_core::remind::Act;
use klobuk_core::remind::{self, EventIndex, Wait, WaitInput, WaitKind};
use klobuk_core::*;
use klobuk_store::serve_pulse::{self, LoopState, ServeMode};
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::text::Span;
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};

use super::app::Action;
use super::overlays::InputTarget;
use super::theme::Mark;
use crate::commands::merge::{EXTRA_ROUND, PARKED, PARKED_ERROR};
use crate::commands::remind::{one_wait_per_ask, owner_asks, waiting_runs, Ask};
use crate::commands::repo::{listed_first, uncommitted, Uncommitted};
use crate::ctx::{limits_line, limits_path, read_limits, Ctx, LimitsLine, CONFIG_FILE, FACTORY_DIR};
use crate::keep_awake::CHARGER_WAIT;
use crate::output::AppError;
use crate::update_check::{self, Newer};
use crate::usage_probe::last_failure;
use crate::worker::{answer_on_its_way, closed_dialog_ids, held_questions, reverifying, PERMISSION_PROMPT};
use crate::worker::{
    is_marked_silent, is_unfinished, open_dialog_questions, read_gate_live, restored_session, GateLive,
    FIX_SENT_BACK,
};

/// The event the merge queue appends when a review round starts (`commands/merge.rs`); its payload
/// carries the `round` number.
pub const REVIEW_STARTED: &str = "merge.review_started";

/// How many events the Log view keeps (the newest).
const LOG_LIMIT: usize = 200;

/// Whether an event is one the steps of a queue item are read from (`views/queue.rs`): the queue's own
/// events and a worker sent back for a gate. The snapshot keeps them for the items in the queue even
/// when they fall outside the newest [`LOG_LIMIT`], so an item that has waited a long time still has
/// its history.
fn is_step_event(kind: &str) -> bool {
    kind.starts_with("merge.") || kind == FIX_SENT_BACK
}

/// A `[[gate]]` of the config: its name and the stages it runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateInfo {
    pub name: String,
    pub when: Vec<GateWhen>,
    /// `paths`: the files the gate is about; `None` when it runs for every change.
    pub paths: Option<Vec<String>>,
}

/// Failed runtime probes in a row before the header says the runtime is down. The probe runs every
/// couple of seconds on a machine that may be loaded; one miss is not an outage.
pub const RUNTIME_DOWN_AFTER: u32 = 3;

/// What the header knows about the runtime, carried from one snapshot to the next.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeState {
    pub ok: Option<bool>,
    pub failures: u32,
    pub reason: Option<String>,
    /// The runs whose pane was last seen running a session without the factory settings.
    pub restored: BTreeSet<IssueId>,
}

impl RuntimeState {
    /// The state after one refresh. `probe` is `None` when this refresh did not ask the runtime (the
    /// store is read more often than the runtime is probed): nothing is learned, the state stays.
    /// A failed probe keeps the last known state until [`RUNTIME_DOWN_AFTER`] of them follow each other;
    /// an answer resets the count.
    pub fn observe(&self, probe: Option<Result<(), String>>) -> RuntimeState {
        match probe {
            None => self.clone(),
            Some(Ok(())) => RuntimeState {
                ok: Some(true),
                failures: 0,
                reason: None,
                ..self.clone()
            },
            Some(Err(reason)) => {
                let failures = self.failures.saturating_add(1);
                RuntimeState {
                    ok: if failures >= RUNTIME_DOWN_AFTER {
                        Some(false)
                    } else {
                        self.ok
                    },
                    failures,
                    reason: Some(reason),
                    ..self.clone()
                }
            }
        }
    }
}

/// Everything the TUI shows, loaded in one pass ([`load_snapshot`]).
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// The questions klobuk holds itself that still have no answer, per issue (`a` answers them).
    pub held: BTreeMap<IssueId, Vec<HeldAsk>>,
    /// The recorded questions whose dialog returned without a choice for them.
    pub closed_dialogs: BTreeSet<i64>,
    /// The recorded question of each dialog a blocked worker shows now.
    pub open_dialogs: BTreeMap<IssueId, Vec<i64>>,
    /// The runs that wait for a reply because their worker stopped, by issue.
    pub owner_asks: BTreeMap<IssueId, Ask>,
    /// The runs whose session runs without the factory settings, or is being reopened for it.
    pub restarted: BTreeSet<IssueId>,
    /// What the last probe of the panes found, carried over the refreshes that do not probe.
    pub restored_panes: BTreeSet<IssueId>,
    pub repo_name: String,
    pub branch: String,
    /// `None` = no probe has answered yet, `Some(true)` = up, `Some(false)` = [`RUNTIME_DOWN_AFTER`]
    /// probes in a row failed. One slow or failed probe does not change it ([`RuntimeState::observe`]).
    pub runtime_ok: Option<bool>,
    /// Probes that failed in a row, ending with the latest one.
    pub runtime_failures: u32,
    /// The error of the latest failed probe; `None` while the runtime answers.
    pub runtime_reason: Option<String>,
    pub max_parallel: usize,
    /// `[scheduler] max_waiting`.
    pub max_waiting: usize,
    /// The ids of the runs that wait for the owner (see [`waiting_runs`]): they take no worker slot.
    pub waiting_runs: BTreeSet<String>,
    pub issues: Vec<Issue>,
    pub claims: Vec<Claim>,
    /// Active runs only.
    pub runs: Vec<Run>,
    /// Every run of every issue, finished ones included: what the Board sums into the cost of an epic.
    pub all_runs: Vec<Run>,
    pub agents: BTreeMap<IssueId, AgentInfo>,
    /// Unread comments addressed to the human (peeked).
    pub inbox: Vec<Comment>,
    /// The permission requests that wait for the owner now, oldest first.
    pub permissions: Vec<Permission>,
    /// Every unanswered QUESTION to the human on a live issue, read or not, oldest first.
    pub questions: Vec<Comment>,
    /// Merge items that have not reached a terminal state.
    pub queue: Vec<MergeItem>,
    /// Newest first.
    pub events: Vec<Event>,
    /// Every planning run the store holds, oldest first; read from all events, not only the kept ones.
    pub plans: Vec<PlanView>,
    /// One row per editable config key, read from `.factory/config.toml`.
    pub config: Vec<ConfigRow>,
    /// When the snapshot was taken, RFC 3339 UTC (the clock of the ages).
    pub now: String,
    /// Seconds east of UTC of the local time zone, for "today" (0 when it cannot be read).
    pub utc_offset_secs: i32,
    /// The newest run of every live issue whose newest run `failed`; `runs` holds active ones only.
    pub failed_runs: Vec<Run>,
    /// The newest BLOCKER comment of every live issue (it carries the worker screen of a blocked run).
    pub blockers: Vec<Comment>,
    /// Every dependency edge (issue, depends on).
    pub deps: Vec<Dep>,
    /// `[review] model`: what a reviewer run is shown with.
    pub review_model: String,
    /// `[review] required`: every merge waits for a reviewer.
    pub review_required: bool,
    /// `[review] on_labels`: an issue with one of these labels waits for a reviewer too.
    pub review_on_labels: Vec<String>,
    /// `[merge] verify_main_after`: the gates run on main after each merge. Off, nothing ever checks main.
    pub verify_main_after: bool,
    /// The latest run of every issue, finished ones included, ordered by issue id.
    // Read by the view tasks that follow (asf-39 .. asf-44): the snapshot is their contract.
    #[allow(dead_code)]
    pub last_runs: Vec<LastRun>,
    /// Merge items merged today (local date), newest first.
    // Read by the view tasks that follow (asf-39 .. asf-44): the snapshot is their contract.
    #[allow(dead_code)]
    pub merged_today: Vec<MergeItem>,
    /// Review issue id to the issue it reviews and the round the merge queue started for it.
    pub review_of: BTreeMap<IssueId, ReviewLink>,
    /// Review issue id to the round it was started for ([`review_rounds`]).
    pub review_rounds: BTreeMap<IssueId, i64>,
    /// Everything that needs the human, oldest first: the one list behind the header count, the banner,
    /// the Now view and the Inbox. Derived from the fields above by [`Snapshot::derive`].
    pub needs_you: Vec<Need>,
    /// Ids of the blocked runs whose owner has answered: the loop sends the answer by itself.
    pub answered: BTreeSet<String>,
    /// Issues whose failed run `klobuk serve` verifies again by itself.
    pub reverifying: BTreeSet<IssueId>,
    /// Comments and dependency status of the issue selected on the Board; loaded on demand
    /// (`Action::LoadDetail`), `None` until then.
    pub detail: Option<IssueDetail>,
    /// The last lines of one worker pane; loaded on demand (`Action::Peek`), `None` until then.
    pub pane_preview: Option<PanePreview>,
    /// What the pulse of `klobuk serve` says about the loop; `None` in a snapshot nobody loaded (the header
    /// and the banners then say nothing about the loop).
    pub serve: Option<LoopInfo>,
    /// The account's usage limits for the second header line; `None` in a snapshot nobody loaded (no
    /// such line then).
    pub limits: Option<LimitsLine>,
    /// The gate run in flight in `klobuk serve`'s slot, from the file it writes ([`GateLive`]); `None`
    /// when nothing runs or the file is older than a live loop would leave it.
    pub gate_live: Option<GateLive>,
    /// Every `[[gate]]` of the config, in order, whatever stage it runs in.
    pub gates: Vec<GateInfo>,
    /// The recorded validations, newest first, of the tasks the Queue view shows.
    pub validations: BTreeMap<IssueId, Vec<Validation>>,
    /// `[review] max_rounds`: after that many rounds the worker is not sent back any more.
    pub review_max_rounds: u32,
    /// The extra rounds of each issue that was given one ([`extra_rounds`]).
    pub extra_rounds: BTreeMap<IssueId, ExtraRounds>,
    /// The newest verdict (a DECISION of a review issue's lane) on each live issue: what the review
    /// step of a queue item shows.
    pub verdicts: BTreeMap<IssueId, Comment>,
    /// How many `changes` verdicts each live issue has had: what `[review] max_rounds` counts.
    pub changes_rounds: BTreeMap<IssueId, usize>,
    /// Tracked files of the main checkout with uncommitted changes; `None` when a merge cannot trip
    /// over any.
    pub uncommitted: Option<Uncommitted>,
    /// `[updates] check`: whether the TUI looks for a newer release.
    pub updates_check: bool,
    /// The newer release an earlier look found.
    pub update: Option<Newer>,
}

/// A run of `klobuk plan new` and whether its process ended without saying how it went.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanView {
    pub run: PlanRun,
    pub cut_off: bool,
}

/// The planning runs of `events` (oldest first). One with no end whose process no longer holds its
/// lock was cut off.
fn load_plans(ctx: &Ctx, events: &[Event]) -> Result<Vec<PlanView>, AppError> {
    let mut runs = plan_runs(events);
    let dead: BTreeSet<String> = runs
        .iter()
        .filter(|r| r.end.is_none() && serve_pulse::plan_alive(&ctx.root, &r.id) == Some(false))
        .map(|r| r.id.clone())
        .collect();
    if !dead.is_empty() {
        // a plan stores its end before it lets go of the lock: read what arrived since `events`
        let newer = ctx
            .store
            .events_since(events.last().map_or(0, |e| e.seq), usize::MAX)?;
        runs = plan_runs(events.iter().chain(&newer));
    }
    Ok(runs
        .into_iter()
        .map(|run| PlanView {
            cut_off: run.end.is_none() && dead.contains(&run.id),
            run,
        })
        .collect())
}

/// `40 s`, `1 min 12 s`.
pub fn span_of(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds} s"),
        _ => format!("{} min {} s", seconds / 60, seconds % 60),
    }
}

/// The loop as [`serve_pulse::liveness`] sees it, with the mode its restart command is shown in and what
/// its pulse says about where it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopInfo {
    pub state: LoopState,
    pub mode: ServeMode,
    /// The process of the pulse; `None` when no pulse was ever written.
    pub pid: Option<u32>,
    /// The Herdr workspace and pane it runs (or ran) in; `None` in a terminal outside Herdr.
    pub workspace_id: Option<String>,
    pub pane_id: Option<String>,
    /// The reason of a stop the loop accepted and is finishing its step for.
    pub stopping: Option<String>,
}

impl LoopInfo {
    /// A state about which no pulse says more.
    pub fn new(state: LoopState, mode: ServeMode) -> LoopInfo {
        LoopInfo {
            state,
            mode,
            pid: None,
            workspace_id: None,
            pane_id: None,
            stopping: None,
        }
    }
}

impl Snapshot {
    /// Takes what is known about the loop. While it waits for the charger the usage limits are left
    /// out: the header would add the age of their reading to the line about the battery.
    pub(crate) fn set_loop(&mut self, serve: Option<LoopInfo>) {
        let waits = serve.as_ref().and_then(|i| i.state.pause_line());
        if waits.is_some_and(|line| line.starts_with(CHARGER_WAIT)) {
            self.limits = None;
        }
        self.serve = serve;
    }

    /// Whether the QUESTION `comment` asks for a wider file scope.
    fn is_scope_request(&self, comment: i64) -> bool {
        self.questions
            .iter()
            .chain(&self.inbox)
            .any(|c| c.id == comment && c.body.trim_start().starts_with("SCOPE:"))
    }

    /// The files of main that stop the approved `item`; `None` for any item that is not parked.
    pub fn parked_files(&self, item: &MergeItem) -> Option<Vec<String>> {
        let parked = item.state == MergeState::Reviewing
            && item
                .last_error
                .as_deref()
                .is_some_and(|e| e.starts_with(PARKED_ERROR));
        if !parked {
            return None;
        }
        // `events` is newest first
        let files = self
            .events
            .iter()
            .find(|e| e.kind == PARKED && e.payload["merge_id"] == item.id)
            .and_then(|e| serde_json::from_value(e.payload["files"].clone()).ok());
        Some(files.unwrap_or_default())
    }

    /// Whether `[review] required` or a label in `[review] on_labels` asks for a reviewer of `id`.
    pub fn review_asked(&self, id: &IssueId) -> bool {
        self.review_required
            || self
                .issue(id)
                .is_some_and(|i| i.labels.iter().any(|l| self.review_on_labels.contains(l)))
    }

    /// Whether a retry of `id` would be refused: a review is asked for, `[review] max_rounds` verdicts
    /// asked for changes and the newest one did not approve.
    pub fn rounds_spent(&self, id: &IssueId) -> bool {
        let rounds = self.changes_rounds.get(id).copied().unwrap_or(0);
        let (limit, _) = self.round_limit(id);
        let approved = self
            .verdicts
            .get(id)
            .is_some_and(|c| matches!(parse_verdict(&c.body), Some(Verdict::Approve)));
        self.review_asked(id) && rounds >= limit && !approved
    }

    /// What the owner does about an item whose rounds are used up.
    pub fn rounds_step(&self, id: &IssueId) -> String {
        if self.offers_extra_round(id) {
            return format!(
                "e gives round {} and sends the findings back",
                self.offered_round(id)
            );
        }
        let (limit, _) = self.round_limit(id);
        format!("raise review.max_rounds (limit {limit} reached), fix, then r")
    }

    /// The `changes` rounds `id` may have, `[review] max_rounds` and its extra ones, and how many of
    /// them are extra (as `commands/merge.rs` counts them).
    fn round_limit(&self, id: &IssueId) -> (usize, usize) {
        let max = self.review_max_rounds as usize;
        let given = self.extra_rounds.get(id).copied().unwrap_or_default();
        let limit = (max + given.count).max(given.last);
        (limit, limit - max)
    }

    /// Whether `klobuk merge extra-round` would take a failed or blocked item of `id`: its rounds are
    /// used up and the newest verdict asked for changes.
    pub fn offers_extra_round(&self, id: &IssueId) -> bool {
        self.rounds_spent(id)
            && self
                .verdicts
                .get(id)
                .is_some_and(|c| matches!(parse_verdict(&c.body), Some(Verdict::Changes(_))))
    }

    /// `4 of 3+1`: the round the key would give.
    pub fn offered_round(&self, id: &IssueId) -> String {
        let max = self.review_max_rounds as usize;
        let round = self.changes_rounds.get(id).copied().unwrap_or(0) + 1;
        let given = self.extra_rounds.get(id).map_or(0, |g| g.count);
        format!("{round} of {max}+{}", (max + given + 1).max(round) - max)
    }

    /// `round 4 of 3+1`, the round an issue with an extra one is at; `None` without one, and once
    /// its rounds have all ended in `changes`.
    pub fn given_round(&self, id: &IssueId) -> Option<String> {
        let (limit, extra) = self.round_limit(id);
        let round = self.changes_rounds.get(id).copied().unwrap_or(0) + 1;
        (extra > 0 && round <= limit).then(|| format!("round {round} of {}+{extra}", self.review_max_rounds))
    }

    /// What `e` does on a failed or blocked item of `id`: asks before the round is given.
    pub fn extra_round_action(&self, id: &IssueId) -> Action {
        if !self.offers_extra_round(id) {
            return Action::Status(format!(
                "{id}: e gives an extra round when the review rounds are used up and the last verdict is changes"
            ));
        }
        Action::Confirm {
            what: format!("give {id} one more review round ({})?", self.offered_round(id)),
            then: Box::new(Action::ExtraRound(id.clone())),
        }
    }

    /// The row of a stopped worker of `id` that waits for a reply.
    /// Whether the run of `id` waits on a permission prompt raised while klobuk holds its questions.
    /// The oldest pending permission request of `id`.
    pub fn permission_of(&self, id: &IssueId) -> Option<i64> {
        self.permissions.iter().find(|p| &p.issue_id == id).map(|p| p.id)
    }

    pub fn blocked_on_prompt(&self, id: &IssueId) -> bool {
        self.run_for(id).is_some_and(|r| {
            r.state == RunState::Blocked && r.exit_reason.as_deref() == Some(PERMISSION_PROMPT)
        })
    }

    pub fn reply_need(&self, id: &IssueId) -> Option<&Need> {
        self.needs_you
            .iter()
            .find(|n| &n.issue == id && matches!(n.source, NeedSource::Reply(_)))
    }

    /// What `stuck` waits for, in a few words: the oldest thing that needs the human.
    fn stuck_waiting(&self) -> Option<String> {
        let n = self.needs_you.first()?;
        Some(match n.source {
            NeedSource::Question(_) | NeedSource::BlockedRun => format!("{} waits for your answer", n.issue),
            NeedSource::Reply(_) => format!("{} waits for your reply", n.issue),
            NeedSource::Permission(_) => format!("{} waits for your permission", n.issue),
            _ => format!("{} {}", n.issue, n.label),
        })
    }

    /// The one-line notice for a loop that is not running (`None` while it runs or when unknown): the
    /// banner under the tabs and the first NEEDS YOU row of the Now view.
    pub fn loop_notice(&self) -> Option<String> {
        let info = self.serve.as_ref()?;
        info.state
            .banner_with(&self.start_advice(info.mode), self.stuck_waiting().as_deref())
    }

    /// The notice with what it means and what to do, for the window `Enter` opens.
    pub fn loop_explanation(&self) -> Option<String> {
        let info = self.serve.as_ref()?;
        info.state
            .explain_with(&self.start_advice(info.mode), self.stuck_waiting().as_deref())
    }

    /// How to start the loop from here: the start key when the runtime answers, else the command for a
    /// terminal of its own. `S` always starts the loop with dispatch (it spends money), so after a loop
    /// that only observed the advice says what `S` does instead of offering it as the same thing.
    fn start_advice(&self, mode: ServeMode) -> String {
        let command = match mode {
            ServeMode::Dispatch => "klobuk serve --dispatch",
            ServeMode::Observe => "klobuk serve",
        };
        match self.runtime_ok {
            Some(true) if mode == ServeMode::Observe => {
                format!("press S to start it with --dispatch, or run {command}")
            }
            Some(true) => format!("press S or run {command}"),
            Some(false) => format!("Herdr is not available, run in a separate terminal: {command}"),
            None => command.to_string(),
        }
    }

    /// What a stop leaves unfinished until the next loop (`left waiting: 2 workers, 1 merge`), and the
    /// gate run it sits out first; `None` when nothing is in flight. A worker that waits for you is not
    /// in flight.
    pub fn left_waiting(&self) -> Option<String> {
        let gate = self.gate_live.as_ref().map(|g| &g.issue);
        // the gate run is finished and recorded before the loop exits, so its item is not left
        let of_gate = |id: &IssueId| Some(id) == gate;
        let workers = self
            .runs
            .iter()
            .filter(|r| {
                matches!(
                    r.state,
                    RunState::Starting | RunState::Working | RunState::Finishing | RunState::Verifying
                )
            })
            .filter(|r| !(r.state == RunState::Verifying && of_gate(&r.issue_id)))
            .count();
        let merges = self
            .queue
            .iter()
            .filter(|m| {
                matches!(
                    m.state,
                    MergeState::Queued
                        | MergeState::Rebasing
                        | MergeState::Gating
                        | MergeState::Merging
                        | MergeState::PrOpen
                )
            })
            .filter(|m| !(m.state == MergeState::Gating && of_gate(&m.issue_id)))
            .count();
        let count = |n: usize, word: &str| match n {
            0 => None,
            1 => Some(format!("1 {word}")),
            n => Some(format!("{n} {word}s")),
        };
        let left: Vec<String> = [count(workers, "worker"), count(merges, "merge")]
            .into_iter()
            .flatten()
            .collect();
        let mut parts = Vec::new();
        if !left.is_empty() {
            parts.push(format!("left waiting: {}", left.join(", ")));
        }
        if let Some(issue) = gate {
            parts.push(format!("the gate run of {issue} finishes first"));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// Whether a task runs, waits in the merge queue or is ready to start: what an uncommitted file can
    /// still get in the way of.
    pub fn work_pending(&self) -> bool {
        !self.runs.is_empty()
            || !self.queue.is_empty()
            || self
                .issues
                .iter()
                .any(|i| i.kind == IssueType::Task && i.status == Status::Ready)
    }

    /// How many of the inbox comments are unread: a resolved BLOCKER is history, not counted.
    pub fn unread(&self) -> usize {
        self.inbox.iter().filter(|c| !is_resolved_blocker(c)).count()
    }

    /// Recomputes the fields that are a pure function of the others (today: `needs_you`).
    pub fn derive(&mut self) {
        self.needs_you = compute_needs(self);
        self.fill_review_links();
        for (review, round) in review_rounds(&self.issues, &self.events) {
            self.review_rounds.entry(review).or_insert(round);
        }
        for (id, given) in extra_rounds(&self.events) {
            self.extra_rounds.entry(id).or_insert(given);
        }
    }

    /// Adds the link of every review issue with a parent and the round of the newest
    /// `merge.review_started` event (the loader reads the round from all events; here only the
    /// events the snapshot holds are known, which is all a snapshot built by hand has).
    fn fill_review_links(&mut self) {
        for issue in self.issues.iter().filter(|i| i.kind == IssueType::Review) {
            let Some(parent) = issue.parent_id.clone() else {
                continue;
            };
            let link = self.review_of.entry(issue.id.clone()).or_insert(ReviewLink {
                reviews: parent.clone(),
                round: None,
            });
            if link.round.is_none() {
                link.round = self
                    .events
                    .iter()
                    .find(|e| e.kind == REVIEW_STARTED && e.issue_id.as_ref() == Some(&parent))
                    .and_then(|e| e.payload["round"].as_i64());
            }
        }
    }

    /// The issue that the review issue `id` reviews; `None` for any other issue.
    pub fn reviewed(&self, id: &IssueId) -> Option<&IssueId> {
        self.review_of.get(id).map(|l| &l.reviews)
    }

    /// `asf-31 (review of asf-24)` for a review issue, the plain id for any other: how a list names
    /// an issue.
    pub fn id_label(&self, id: &IssueId) -> String {
        match self.reviewed(id) {
            Some(of) => format!("{id} (review of {of})"),
            None => id.to_string(),
        }
    }

    /// `asf-24 · opus · round 1`, what a reviewer's row reads: the reviewed issue comes first, so a
    /// cut row still names it. Parts that are unknown are left out.
    pub fn reviewer_text(&self, review: &IssueId) -> String {
        let link = self.review_of.get(review);
        [
            link.map(|l| l.reviews.to_string()),
            Some(self.review_model.clone()).filter(|m| !m.is_empty()),
            link.and_then(|l| l.round).map(|n| format!("round {n}")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
    }

    pub fn issue(&self, id: &IssueId) -> Option<&Issue> {
        self.issues.iter().find(|i| &i.id == id)
    }

    /// The runtime health to hand to the next [`load_snapshot`].
    pub fn runtime_state(&self) -> RuntimeState {
        RuntimeState {
            ok: self.runtime_ok,
            failures: self.runtime_failures,
            reason: self.runtime_reason.clone(),
            restored: self.restored_panes.clone(),
        }
    }

    /// The active worker and reviewer runs, counted by the scheduler's own function, so the header
    /// can never disagree with `klobuk run plan`. `workers` includes the waiting ones, which hold no
    /// slot ([`scheduler::RunCounts::working`]). `runs` is every run that has not ended, which is more
    /// than that: stalled and over-budget runs are not counted.
    pub fn run_counts(&self) -> scheduler::RunCounts {
        scheduler::count_active_runs(&self.issues, &self.runs, &self.waiting_runs)
    }

    /// The active run of `id`.
    pub fn run_for(&self, id: &IssueId) -> Option<&Run> {
        self.runs.iter().find(|r| &r.issue_id == id)
    }

    /// The latest run of `id`, active or finished.
    #[allow(dead_code)] // for the view tasks that follow
    pub fn last_run(&self, id: &IssueId) -> Option<&LastRun> {
        self.last_runs.iter().find(|r| &r.issue == id)
    }

    /// The pane preview of `id`, when that is the pane that was read last.
    #[allow(dead_code)] // for the view tasks that follow
    pub fn preview_of(&self, id: &IssueId) -> Option<&str> {
        self.pane_preview
            .as_ref()
            .filter(|p| &p.issue == id)
            .map(|p| p.text.as_str())
    }

    /// The Board detail of `id`, when that is the issue it was loaded for.
    pub fn detail_of(&self, id: &IssueId) -> Option<&IssueDetail> {
        self.detail.as_ref().filter(|d| &d.issue == id)
    }
}

/// The latest run of one issue, flattened to what a row needs.
#[allow(dead_code)] // read by the view tasks that follow
#[derive(Debug, Clone, PartialEq)]
pub struct LastRun {
    pub issue: IssueId,
    pub run_id: String,
    pub state: RunState,
    pub cost: f64,
    pub budget: Option<f64>,
    pub tool_calls: i64,
    pub started_at: String,
    pub finished_at: Option<String>,
    /// `[review] model` for a reviewer, `[worker] model` otherwise (`None` = the Claude default).
    pub model: Option<String>,
    pub pane: Option<String>,
    /// Claude Code's `--name` of the session. The store does not keep it, so it is `None` for now.
    pub session_name: Option<String>,
}

/// A review issue's link to the issue it reviews.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewLink {
    /// The reviewed issue (the review issue's parent).
    pub reviews: IssueId,
    /// The round from the newest `merge.review_started` event of the reviewed issue.
    pub round: Option<i64>,
}

/// The extra review rounds of one issue: how many the owner gave and the round of the newest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtraRounds {
    pub count: usize,
    pub last: usize,
}

fn extra_rounds(events: &[Event]) -> BTreeMap<IssueId, ExtraRounds> {
    let mut all: BTreeMap<IssueId, ExtraRounds> = BTreeMap::new();
    for e in events.iter().filter(|e| e.kind == EXTRA_ROUND) {
        let Some(id) = &e.issue_id else { continue };
        let given = all.entry(id.clone()).or_default();
        given.count += 1;
        let round = e.payload["round"].as_u64().unwrap_or(0) as usize;
        given.last = given.last.max(round);
    }
    all
}

/// The round of every review issue: the one of the newest `merge.review_started` event of its task
/// that is not later than the review issue itself. [`ReviewLink::round`] is the task's newest round
/// instead, whichever review issue is asked for.
fn review_rounds(issues: &[Issue], events: &[Event]) -> BTreeMap<IssueId, i64> {
    issues
        .iter()
        .filter(|i| i.kind == IssueType::Review)
        .filter_map(|review| {
            let task = review.parent_id.as_ref()?;
            let created = parse_time(&review.created_at)?;
            let started = events
                .iter()
                .filter(|e| e.kind == REVIEW_STARTED && e.issue_id.as_ref() == Some(task))
                .filter(|e| parse_time(&e.ts).is_some_and(|t| t <= created))
                .max_by_key(|e| e.seq)?;
            Some((review.id.clone(), started.payload["round"].as_i64()?))
        })
        .collect()
}

/// Comments and dependency status of one issue.
#[allow(dead_code)] // read by the view tasks that follow
#[derive(Debug, Clone, PartialEq)]
pub struct IssueDetail {
    pub issue: IssueId,
    pub comments: Vec<Comment>,
    /// The comments on the review issues of this one: a verdict may be posted there.
    pub review_comments: Vec<Comment>,
    /// What the issue depends on, with the status of each.
    pub deps: Vec<(IssueId, Status)>,
}

/// The last lines of a worker pane.
#[allow(dead_code)] // read by the view tasks that follow
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanePreview {
    pub issue: IssueId,
    pub text: String,
}

/// An editable config key with its current value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigRow {
    pub key: String,
    pub description: String,
    /// What the Config view shows (`(unset)` for an optional key that is absent).
    pub value: String,
    /// What the input prompt is prefilled with (empty for an unset key).
    pub raw: String,
}

/// Rows for every [`editable_keys`] entry, with values taken from the TOML text `toml`.
/// A file that does not parse yields `(unreadable)` rows so the view never shows stale defaults.
pub fn config_rows(toml: &str) -> Vec<ConfigRow> {
    let root = Config::from_toml(toml)
        .ok()
        .and_then(|c| serde_json::to_value(&c).ok());
    editable_keys()
        .iter()
        .map(|(key, description)| {
            let (value, raw) = match &root {
                None => ("(unreadable)".to_string(), String::new()),
                Some(root) => match lookup(root, key) {
                    None | Some(serde_json::Value::Null) => ("(unset)".to_string(), String::new()),
                    Some(serde_json::Value::String(s)) => (s.clone(), s.clone()),
                    Some(other) => (other.to_string(), other.to_string()),
                },
            };
            ConfigRow {
                key: (*key).to_string(),
                description: (*description).to_string(),
                value,
                raw,
            }
        })
        .collect()
}

/// Ids of the QUESTION comments to the human among `comments` that nobody has answered. A question
/// counts as answered when an ANSWER comment replies to it (`--reply-to`) or `resolved_at` is set;
/// the same rule `klobuk issue finish` applies.
pub fn unanswered_questions(comments: &[Comment]) -> Vec<i64> {
    comments
        .iter()
        .filter(|q| q.kind == CommentType::Question && q.to_lane == LANE_HUMAN && q.resolved_at.is_none())
        .filter(|q| {
            !comments
                .iter()
                .any(|a| a.kind == CommentType::Answer && a.reply_to == Some(q.id))
        })
        .map(|q| q.id)
        .collect()
}

// ---------------------------------------------------------------------------------------------
// NEEDS YOU
// ---------------------------------------------------------------------------------------------

/// Where a NEEDS YOU row comes from (its kind).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NeedSource {
    /// A run in `blocked`: the agent sits on a prompt.
    BlockedRun,
    /// An unanswered QUESTION comment to the human (its comment id).
    Question(i64),
    /// A run in `failed`, `stalled` or `over_budget`.
    Run(RunState),
    /// A worker that ended its turn and waits for a reply to this comment (its id).
    Reply(i64),
    /// A merge item in `failed` or `blocked`.
    Merge(MergeState),
    /// A permission request, by its number.
    Permission(i64),
}

/// One thing that needs the human.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    pub issue: IssueId,
    pub source: NeedSource,
    /// `question`, `failed`, `stalled`, `over_budget`, `merge failed` or `merge blocked`.
    pub label: String,
    /// One line of text: the question, the screen line of the prompt, the exit reason, the error.
    pub text: String,
    /// RFC 3339 UTC time the thing started waiting; the age and the order come from it.
    pub since: String,
    pub act: Act,
}

/// What the owner does about a parked item.
pub const PARKED_ADVICE: &str = "commit or stash the files in the repository root";

/// Why a parked item waits, naming the first files and counting the rest.
pub fn parked_reason(files: &[String]) -> String {
    format!("main has uncommitted changes: {}", listed_first(files, 2))
}

impl Need {
    /// A merge item that is approved and waits for a clean main. No key acts on it.
    pub fn is_parked(&self) -> bool {
        self.source == NeedSource::Merge(MergeState::Reviewing)
    }
}

/// A BLOCKER whose cause is gone.
pub fn is_resolved_blocker(c: &Comment) -> bool {
    c.kind == CommentType::Blocker && c.resolved_at.is_some()
}

/// The first non-empty line of `s`, trimmed.
pub fn first_line(s: &str) -> Option<&str> {
    s.lines().map(str::trim).find(|l| !l.is_empty())
}

/// What an unknown reading means: with no worker or reviewer turn in progress nothing can report, so
/// it is said as "not measured"; a session that should report and does not is named as the problem.
pub(crate) fn limits_words(
    mut line: LimitsLine,
    reading: Option<&Reading>,
    in_turn: bool,
    silent: &[IssueId],
    now: i64,
) -> LimitsLine {
    if !line.text.starts_with("limits: unknown") {
        return line;
    }
    // why the probe failed stays said: it runs just when no session reports
    let probe = line.text.find("probe failed").map(|at| {
        let tail = &line.text[at..];
        tail.strip_suffix(')').unwrap_or(tail).to_string()
    });
    if !silent.is_empty() {
        let ids: Vec<&str> = silent.iter().map(IssueId::as_str).collect();
        line.text.push_str(&format!(
            " · no report from {} (its session runs without the factory settings?)",
            ids.join(", ")
        ));
        line.shorter = vec![format!("limits: unknown (no report from {})", ids.join(", "))];
    } else if !in_turn {
        let windows: Vec<(WindowKind, Window)> = reading
            .into_iter()
            .flat_map(|r| {
                [
                    (WindowKind::FiveHour, r.five_hour),
                    (WindowKind::Weekly, r.seven_day),
                ]
            })
            .filter_map(|(kind, w)| Some((kind, w?)))
            .collect();
        let last = match windows.iter().map(|(_, w)| w.observed_at).max() {
            Some(at) => {
                let used: Vec<String> = windows
                    .iter()
                    .map(|(kind, w)| format!("{} {:.0}%", kind.label(), w.used_percentage))
                    .collect();
                let age = serve_pulse::fmt_age((now - at).max(0));
                format!("last: {}, {age} ago", used.join(" · "))
            }
            None => "no reading yet".to_string(),
        };
        let (why, short) = match probe {
            Some(p) => (format!("; {p}"), " (probe failed)"),
            None => (String::new(), ""),
        };
        line.text = format!("limits: not measured, no session is running ({last}{why})");
        line.shorter = vec![format!("limits: not measured{short}")];
    }
    line
}

/// The row `w` makes in NEEDS YOU, with the words the TUI shows when the wait has no text of its own;
/// `None` for a wait that no key acts on (a blocked issue).
fn need_of(w: Wait) -> Option<Need> {
    let act = w.act?;
    let (source, label, fallback) = match w.waiting.kind {
        WaitKind::RunBlocked => match w.comment {
            // the key of a stopped worker's wait names the kind of its comment
            Some(id) if w.waiting.key.starts_with("blocker:") => {
                (NeedSource::Reply(id), "blocker", "waits for your reply")
            }
            Some(id) => (NeedSource::Reply(id), "question", "waits for your reply"),
            None => (NeedSource::BlockedRun, "question", "waiting for your answer"),
        },
        WaitKind::Question => (NeedSource::Question(w.comment?), "question", "(empty question)"),
        WaitKind::RunFailed => (
            NeedSource::Run(RunState::Failed),
            "failed",
            "no exit reason recorded",
        ),
        WaitKind::RunStalled => (
            NeedSource::Run(RunState::Stalled),
            "stalled",
            "no exit reason recorded",
        ),
        WaitKind::RunOverBudget => (
            NeedSource::Run(RunState::OverBudget),
            "over_budget",
            "no exit reason recorded",
        ),
        WaitKind::MergeFailed => (
            NeedSource::Merge(MergeState::Failed),
            "merge failed",
            "no error recorded",
        ),
        WaitKind::MergeBlocked => (
            NeedSource::Merge(MergeState::Blocked),
            "merge blocked",
            "no error recorded",
        ),
        WaitKind::Permission => (
            NeedSource::Permission(w.waiting.key.strip_prefix("permission:")?.parse().ok()?),
            "permission request",
            "a permission request waits",
        ),
        WaitKind::IssueBlocked | WaitKind::Blocker => return None,
    };
    let text = match w.waiting.reason {
        r if r.is_empty() => fallback.to_string(),
        r => r,
    };
    Some(Need {
        issue: w.waiting.issue,
        source,
        label: label.into(),
        text,
        since: w.waiting.since,
        act,
    })
}

/// What needs the human: one row per issue, oldest first. The waits come from [`remind::waits`], the
/// rule `klobuk serve` reminds by (what waits, what does not, in which order); this keeps the ones a key
/// acts on. When several wait on one issue the row is the first of them, the most urgent
/// ([`WaitKind::urgency`]), and its age is the oldest one's.
pub fn compute_needs(snap: &Snapshot) -> Vec<Need> {
    // `events` is newest first; the index wants them in the order they happened.
    let mut index = EventIndex::default();
    snap.events.iter().rev().for_each(|e| index.absorb(e));
    let runs: Vec<Run> = snap.runs.iter().chain(&snap.failed_runs).cloned().collect();
    // no row stands for a BLOCKER that is only news
    // the sessions sit on these: the questions of an open, a held or a dismissed dialog
    let asking: BTreeSet<i64> = snap
        .open_dialogs
        .values()
        .flatten()
        .copied()
        .chain(snap.held.values().flatten().map(|a| a.id))
        .chain(snap.closed_dialogs.iter().copied())
        .collect();
    let waits = remind::waits(&WaitInput {
        news: &[],
        asking: &asking,
        answered: &snap.answered,
        reverifying: &snap.reverifying,
        issues: &snap.issues,
        runs: &runs,
        queue: &snap.queue,
        questions: &snap.questions,
        blockers: &snap.blockers,
        index: &index,
        permissions: &snap.permissions,
    });
    let mut rows: Vec<Need> = Vec::new();
    for need in one_wait_per_ask(waits, &snap.owner_asks)
        .into_iter()
        .filter_map(need_of)
        .map(|mut n| {
            if matches!(n.source, NeedSource::Question(id) if snap.closed_dialogs.contains(&id)) {
                n.text = format!("dialog closed without a choice: {}", n.text);
            }
            n
        })
    {
        match rows.iter_mut().find(|r| r.issue == need.issue) {
            None => rows.push(need),
            Some(row) => row.since = row.since.clone().min(need.since),
        }
    }
    // the queue rules of `remind` know no parked item: it is `reviewing`, and no key acts on it
    for item in &snap.queue {
        let Some(files) = snap.parked_files(item) else {
            continue;
        };
        if rows.iter().all(|r| r.issue != item.issue_id) {
            rows.push(Need {
                issue: item.issue_id.clone(),
                source: NeedSource::Merge(MergeState::Reviewing),
                label: "merge waiting".into(),
                text: parked_reason(&files),
                since: item.updated_at.clone(),
                // never printed for a parked row: see `Need::is_parked`
                act: Act::Retry,
            });
        }
    }
    // RFC 3339 UTC strings sort by time; the issue id keeps ties stable.
    rows.sort_by(|a, b| (&a.since, &a.issue).cmp(&(&b.since, &b.issue)));
    rows
}

// ---------------------------------------------------------------------------------------------
// Time, text and list helpers shared by the views
// ---------------------------------------------------------------------------------------------

pub fn parse_time(ts: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(ts, &Rfc3339).ok()
}

/// The zone of the snapshot (`utc_offset_secs`), UTC when it is out of range.
pub fn offset_of(snap: &Snapshot) -> UtcOffset {
    UtcOffset::from_whole_seconds(snap.utc_offset_secs).unwrap_or(UtcOffset::UTC)
}

/// How long ago `since` was, as the rows print it: `<1 min`, `4 min`, `3 h`, `2 d`. `-` when either
/// time does not parse.
pub fn age(now: &str, since: &str) -> String {
    let (Some(now), Some(since)) = (parse_time(now), parse_time(since)) else {
        return "-".into();
    };
    let secs = (now - since).whole_seconds().max(0);
    match secs {
        0..=59 => "<1 min".into(),
        60..=3599 => format!("{} min", secs / 60),
        3600..=86399 => format!("{} h", secs / 3600),
        _ => format!("{} d", secs / 86400),
    }
}

/// `$0.50 / $10`: cost with cents, budget without them when it is a whole number.
pub fn money(cost: f64, budget: Option<f64>) -> String {
    match budget {
        Some(b) if b.fract() == 0.0 => format!("${cost:.2} / ${b:.0}"),
        Some(b) => format!("${cost:.2} / ${b:.2}"),
        None => format!("${cost:.2}"),
    }
}

/// Columns `s` takes on the screen (wide characters count twice).
pub fn text_width(s: &str) -> usize {
    Span::raw(s).width()
}

fn char_width(c: char) -> usize {
    Span::raw(c.to_string()).width()
}

/// The first line of `s`, cut to `n` columns with a trailing `…` when it does not fit.
pub fn trunc(s: &str, n: usize) -> String {
    let s = s.lines().next().unwrap_or("");
    if text_width(s) <= n {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = char_width(c);
        if used + w + 1 > n {
            break;
        }
        out.push(c);
        used += w;
    }
    if n > 0 {
        out.push('…');
    }
    out
}

/// `s` cut with [`trunc`], then padded with blanks to exactly `n` columns.
pub fn fit(s: &str, n: usize) -> String {
    let cut = trunc(s, n);
    let pad = n.saturating_sub(text_width(&cut));
    format!("{cut}{}", " ".repeat(pad))
}

/// Greedy word wrap to `width` columns, so a scroll range is known exactly. Blank lines survive,
/// leading indentation is kept, and a word longer than a line is split.
pub fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in text.lines() {
        if raw.trim().is_empty() {
            out.push(String::new());
            continue;
        }
        let indent = (raw.len() - raw.trim_start().len()).min(width / 2);
        let mut cur = " ".repeat(indent);
        let mut cur_len = indent;
        let mut fresh = true; // no word on this line yet
        for word in raw.split_whitespace() {
            let chars: Vec<char> = word.chars().collect();
            for piece in chars.chunks(width) {
                let pl = piece.len();
                if !fresh && cur_len + 1 + pl > width {
                    out.push(std::mem::replace(&mut cur, " ".repeat(indent)));
                    cur_len = indent;
                    fresh = true;
                }
                if fresh && cur_len + pl > width {
                    cur.clear(); // a full-width piece leaves no room for the indent
                    cur_len = 0;
                }
                if !fresh {
                    cur.push(' ');
                    cur_len += 1;
                }
                cur.extend(piece);
                cur_len += pl;
                fresh = false;
            }
        }
        if !fresh {
            out.push(cur);
        }
    }
    out
}

/// One question klobuk holds for a worker, as its window shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldAsk {
    /// The QUESTION comment the answer replies to.
    pub id: i64,
    pub header: String,
    pub question: String,
    /// Label and description of each option.
    pub options: Vec<(String, String)>,
    pub multi: bool,
}

/// The unanswered held questions of `runs`.
pub fn held_asks(store: &impl IssueStore, runs: &[Run]) -> Result<BTreeMap<IssueId, Vec<HeldAsk>>, AppError> {
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    let mut held = BTreeMap::new();
    for run in runs {
        let asks: Vec<HeldAsk> = held_questions(store, run)?
            .into_iter()
            .filter(|q| q.answer.is_none())
            .map(|q| HeldAsk {
                id: q.id,
                header: text(&q.ask["header"]),
                question: q.ask["question"].as_str().map_or(q.text, str::to_string),
                options: q.ask["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|o| (text(&o["label"]), text(&o["description"])))
                    .collect(),
                multi: q.ask["multiSelect"] == true,
            })
            .collect();
        if !asks.is_empty() {
            held.insert(run.issue_id.clone(), asks);
        }
    }
    Ok(held)
}

/// `a` on a row of an issue: the answer overlay for a blocked run; anything else says why not.
pub fn answer_blocked(snap: &Snapshot, id: IssueId) -> Action {
    if snap.permission_of(&id).is_some() {
        // the app opens the window of the request
        Action::OpenAnswer(id)
    } else if snap.reply_need(&id).is_some() {
        stopped_reply_input(snap, id)
    } else if snap.run_for(&id).is_some_and(|r| r.state == RunState::Blocked) {
        Action::OpenAnswer(id)
    } else {
        Action::Status(format!("{id} has no blocked run to answer"))
    }
}

/// What a typed line says about the scope when it answers a `SCOPE:` request.
const SCOPE_NOTE: &str = "; typed text does not change the scope";

/// `a` on a stopped worker: the reply that makes it go on.
pub fn stopped_reply_input(snap: &Snapshot, id: IssueId) -> Action {
    let scope = matches!(
        snap.reply_need(&id).map(|n| &n.source),
        Some(NeedSource::Reply(c)) if snap.is_scope_request(*c)
    );
    let note = if scope { SCOPE_NOTE } else { "" };
    Action::OpenInput {
        prompt: format!("reply to {id} (the worker goes on after it{note})"),
        buf: String::new(),
        target: InputTarget::Reply(id),
    }
}

/// `a` on a QUESTION: the answer window while its worker shows a dialog, the reply when the worker
/// stopped, else a typed answer. Typed text never changes the scope of a `SCOPE:` request.
pub fn answer_question(snap: &Snapshot, id: IssueId, question: i64) -> Action {
    if snap.permission_of(&id).is_some() {
        return Action::OpenAnswer(id);
    }
    if snap.reply_need(&id).is_some() {
        return stopped_reply_input(snap, id);
    }
    // the recorded dialog says it, not the run state, which lags a tick behind
    // the pane first: a worker stopped on a permission prompt goes nowhere until it is answered
    if snap.blocked_on_prompt(&id) {
        return Action::OpenAnswer(id);
    }
    // a held question shows no dialog, also when the store still lists it as open
    let held = snap
        .held
        .get(&id)
        .is_some_and(|asks| asks.iter().any(|a| a.id == question));
    if !held && snap.open_dialogs.get(&id).is_some_and(|q| q.contains(&question)) {
        return Action::OpenAnswer(id);
    }
    let note = if snap.is_scope_request(question) {
        SCOPE_NOTE
    } else {
        ""
    };
    Action::OpenInput {
        prompt: format!("answer {id} (#{question}{note})"),
        buf: String::new(),
        target: InputTarget::Answer(id, question),
    }
}

/// `x` on a row of an issue: abort its active run, after a confirmation.
pub fn abort_run(snap: &Snapshot, id: IssueId) -> Action {
    if snap.run_for(&id).is_some() {
        Action::Confirm {
            what: format!("abort {id}?"),
            then: Box::new(Action::Abort(id)),
        }
    } else {
        Action::Status(format!("{id} has no active run"))
    }
}

/// `r` on a row of an issue: the input line that sends the issue's worker a message.
pub fn reply_input(id: IssueId) -> Action {
    Action::OpenInput {
        prompt: format!("reply to {id}"),
        buf: String::new(),
        target: InputTarget::Reply(id),
    }
}

/// Whether a run in `state` waits for the human or has gone wrong (the red `■`).
pub fn run_needs_you(state: RunState) -> bool {
    matches!(
        state,
        RunState::Blocked | RunState::Stalled | RunState::OverBudget | RunState::Failed
    )
}

/// The status symbol of a card or row for `issue`: a run decides first, then a failed or blocked
/// merge item, then the issue's own status.
pub fn issue_mark(snap: &Snapshot, issue: &Issue) -> Mark {
    if let Some(r) = snap.run_for(&issue.id) {
        return if run_needs_you(r.state) {
            Mark::Needs
        } else if issue.kind == IssueType::Review {
            Mark::Review
        } else {
            Mark::Working
        };
    }
    let failed_run = snap.failed_runs.iter().any(|r| r.issue_id == issue.id);
    let failed_merge = snap
        .queue
        .iter()
        .any(|m| m.issue_id == issue.id && matches!(m.state, MergeState::Failed | MergeState::Blocked));
    match issue.status {
        _ if failed_run || failed_merge => Mark::Needs,
        Status::Validating | Status::InReview => Mark::Review,
        Status::Done => Mark::Done,
        _ => Mark::Waiting,
    }
}

/// The selection after a navigation key (`j`/`k`/arrows, `g`/`G`/Home/End) over `rows` rows, or `None`
/// when `key` does not navigate. `selected` is clamped first, so a stale index is never an error.
pub fn move_selection(key: &KeyEvent, selected: usize, rows: usize) -> Option<usize> {
    let last = rows.saturating_sub(1);
    let cur = selected.min(last);
    Some(match key.code {
        KeyCode::Char('j') | KeyCode::Down => (cur + 1).min(last),
        KeyCode::Char('k') | KeyCode::Up => cur.saturating_sub(1),
        KeyCode::Char('g') | KeyCode::Home => 0,
        KeyCode::Char('G') | KeyCode::End => last,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------------------------

/// `.factory/config.toml` text with the BOM dropped and CRLF turned into LF (as `klobuk config` reads it).
pub fn read_config_text(root: &Path) -> std::io::Result<String> {
    let raw = std::fs::read_to_string(root.join(FACTORY_DIR).join(CONFIG_FILE))?;
    Ok(raw.trim_start_matches('\u{feff}').replace("\r\n", "\n"))
}

/// Loads everything the TUI shows. `rt` adds live agent states and one health probe (both skipped when
/// `None`); `prev_runtime` is the health the last snapshot ended with, which a skipped or failed probe
/// leaves in place (see [`RuntimeState::observe`]).
///
/// The settings it carries (`max_parallel`, the review and merge switches, the models of the runs)
/// come from `.factory/config.toml` as it is now, not from the `Ctx` loaded when the TUI started, so an
/// edit made from the Config view, `klobuk config set` or an editor shows at the next refresh. A file that
/// is missing or does not parse leaves the settings of the `Ctx`.
pub fn load_snapshot(
    ctx: &Ctx,
    rt: Option<&dyn AgentRuntime>,
    prev_agents: &BTreeMap<IssueId, AgentInfo>,
    prev_runtime: &RuntimeState,
) -> Result<Snapshot, AppError> {
    let store = &ctx.store;
    let config_text = read_config_text(&ctx.root).ok();
    let live_config = config_text
        .as_deref()
        .and_then(|text| Config::from_toml(text).ok());
    let cfg = live_config.as_ref().unwrap_or(&ctx.config);
    let runs = store.runs(None, true)?;
    let mut agents = prev_agents.clone();
    let mut runtime = prev_runtime.observe(None);
    let mut restored_panes = prev_runtime.restored.clone();
    restored_panes.retain(|id| runs.iter().any(|r| &r.issue_id == id));
    if let Some(rt) = rt {
        runtime = prev_runtime.observe(Some(rt.health().map(|_| ()).map_err(|e| e.to_string())));
        for r in &runs {
            if let (Some(pane), Some(name)) = (&r.pane_id, &r.agent_name) {
                let h = AgentHandle {
                    name: name.clone(),
                    pane_id: pane.clone(),
                    workspace_id: r.workspace_id.clone().unwrap_or_default(),
                };
                if let Ok(info) = rt.info(&h) {
                    agents.insert(r.issue_id.clone(), info);
                }
                // a pane that could not be looked at keeps what was seen before
                match rt.command_lines(&h) {
                    Ok(l) if restored_session(&l).is_some() => {
                        restored_panes.insert(r.issue_id.clone());
                    }
                    Ok(_) => {
                        restored_panes.remove(&r.issue_id);
                    }
                    Err(_) => {}
                }
            }
        }
    }
    let mut restarted = restored_panes.clone();
    for r in &runs {
        if is_unfinished(store, r)? {
            restarted.insert(r.issue_id.clone());
        }
    }
    let merge_all = store.merge_queue()?;
    let mut events = store.events_since(0, usize::MAX)?;
    // read from every event too: a question can stay open longer than the log keeps its lines
    let closed_dialogs = closed_dialog_ids(&events, false);
    // The review round is read from every event, before the log is cut to its newest lines.
    let rounds: BTreeMap<IssueId, i64> = events
        .iter()
        .filter(|e| e.kind == REVIEW_STARTED)
        .filter_map(|e| Some((e.issue_id.clone()?, e.payload["round"].as_i64()?)))
        .collect(); // ordered by seq: the last (newest) round of an issue wins
    let issues = store.list_issues(&IssueFilter::default())?;
    let review_rounds = review_rounds(&issues, &events);
    let extra_rounds = extra_rounds(&events);
    let plans = load_plans(ctx, &events)?;
    let mut older: Vec<Event> = Vec::new();
    if events.len() > LOG_LIMIT {
        let newest = events.split_off(events.len() - LOG_LIMIT);
        // what the steps of a queued item are read from stays, as far back as the item goes
        older = std::mem::replace(&mut events, newest)
            .into_iter()
            .filter(|e| is_step_event(&e.kind))
            .filter(|e| {
                merge_all
                    .iter()
                    .any(|m| !m.state.is_terminal() && e.issue_id.as_ref() == Some(&m.issue_id))
            })
            .collect();
    }
    events.reverse();
    older.reverse();
    events.append(&mut older);
    // Unanswered questions are read from all comments, not the inbox: marking the inbox read must
    // not hide a question that still blocks `klobuk issue finish`. The newest BLOCKER of each live
    // issue rides along: it quotes the screen of a blocked worker.
    let mut questions = Vec::new();
    let mut blockers = Vec::new();
    let mut verdicts: BTreeMap<IssueId, Comment> = BTreeMap::new();
    let mut changes_rounds: BTreeMap<IssueId, usize> = BTreeMap::new();
    for issue in issues
        .iter()
        .filter(|i| !matches!(i.status, Status::Done | Status::Cancelled))
    {
        let comments = store.comments(&issue.id)?;
        let lanes: Vec<String> = issues
            .iter()
            .filter(|i| i.kind == IssueType::Review && i.parent_id.as_ref() == Some(&issue.id))
            .flat_map(|i| [i.id.to_string(), format!("agent:{}", i.id)])
            .collect();
        if let Some(verdict) = comments
            .iter()
            .filter(|c| c.kind == CommentType::Decision && lanes.contains(&c.author))
            .max_by_key(|c| c.id)
        {
            verdicts.insert(issue.id.clone(), verdict.clone());
        }
        let rounds = comments
            .iter()
            .filter(|c| c.kind == CommentType::Decision && lanes.contains(&c.author))
            .filter(|c| matches!(parse_verdict(&c.body), Some(Verdict::Changes(_))))
            .count();
        if rounds > 0 {
            changes_rounds.insert(issue.id.clone(), rounds);
        }
        let open = unanswered_questions(&comments);
        blockers.extend(
            comments
                .iter()
                .filter(|c| c.kind == CommentType::Blocker)
                .max_by_key(|c| c.id)
                .cloned(),
        );
        questions.extend(comments.into_iter().filter(|c| open.contains(&c.id)));
    }
    questions.sort_by(|a, b| (&a.created_at, a.id).cmp(&(&b.created_at, b.id)));
    // `runs` is active-only, so a `failed` run is found among all runs: the newest run of a live
    // issue, when it failed and no run of the issue is active.
    let all_runs = store.runs(None, false)?;
    let mut newest: BTreeMap<IssueId, Run> = BTreeMap::new();
    for r in &all_runs {
        if newest.get(&r.issue_id).is_none_or(|n| r.attempt > n.attempt) {
            newest.insert(r.issue_id.clone(), r.clone());
        }
    }
    let failed_runs: Vec<Run> = issues
        .iter()
        .filter(|i| !matches!(i.status, Status::Done | Status::Cancelled))
        .filter_map(|i| newest.get(&i.id).cloned())
        .filter(|r| r.state == RunState::Failed)
        .collect();
    let is_review = |id: &IssueId| issues.iter().any(|i| &i.id == id && i.kind == IssueType::Review);
    let last_runs: Vec<LastRun> = newest
        .values()
        .map(|r| LastRun {
            issue: r.issue_id.clone(),
            run_id: r.id.clone(),
            state: r.state,
            cost: r.cost_usd,
            budget: r.budget_usd,
            tool_calls: r.tool_calls,
            started_at: r.started_at.clone(),
            finished_at: r.finished_at.clone(),
            model: if is_review(&r.issue_id) {
                Some(cfg.review.model.clone())
            } else {
                cfg.worker.model.clone()
            },
            pane: r.pane_id.clone(),
            session_name: None,
        })
        .collect();
    let review_of: BTreeMap<IssueId, ReviewLink> = issues
        .iter()
        .filter(|i| i.kind == IssueType::Review)
        .filter_map(|i| {
            let parent = i.parent_id.clone()?;
            let round = rounds.get(&parent).copied();
            Some((
                i.id.clone(),
                ReviewLink {
                    reviews: parent,
                    round,
                },
            ))
        })
        .collect();
    // `time`'s local-offset support is enabled workspace-wide by ratatui; UTC when it cannot be read.
    let utc_offset_secs = UtcOffset::current_local_offset().map_or(0, |o| o.whole_seconds());
    let now = now_rfc3339();
    let gate_live = read_gate_live(&ctx.root).filter(|l| l.is_fresh(&now));
    // shortcut: one `git status` per refresh; cache it when a large repository makes the refresh lag.
    // A failed check shows no warning: `klobuk repo doctor` says why.
    let uncommitted = uncommitted(&ctx.root, cfg, &issues).ok().flatten();
    let owner_asks = owner_asks(store, &runs)?;
    let waiting_runs = waiting_runs(store, &runs)?;
    let held = held_asks(store, &runs)?;
    let mut open_dialogs = BTreeMap::new();
    for run in &runs {
        let ids = open_dialog_questions(store, run)?;
        if !ids.is_empty() {
            open_dialogs.insert(run.issue_id.clone(), ids);
        }
    }
    // the comment a stopped worker waits on may be older than the issue's newest BLOCKER
    for (issue, ask) in &owner_asks {
        if !ask.question && !blockers.iter().any(|c| c.id == ask.comment) {
            blockers.extend(store.comments(issue)?.into_iter().find(|c| c.id == ask.comment));
        }
    }
    let mut answered = BTreeSet::new();
    for run in &runs {
        if answer_on_its_way(store, run)? {
            answered.insert(run.id.clone());
        }
    }
    let silent: Vec<IssueId> = runs
        .iter()
        .filter(|r| is_marked_silent(&ctx.root, r))
        .map(|r| r.issue_id.clone())
        .collect();
    // a `finishing` worker has handed over its report and waits for the gate slot: it reports nothing
    let in_turn = runs
        .iter()
        .any(|r| matches!(r.state, RunState::Starting | RunState::Working));
    let reading = limits_path().and_then(|p| read_limits(&p));
    let unix = time::OffsetDateTime::now_utc().unix_timestamp();
    let limits = limits_words(
        limits_line(
            reading.as_ref(),
            &cfg.limits,
            unix,
            limits_path().and_then(|p| last_failure(&p)),
        ),
        reading.as_ref(),
        in_turn,
        &silent,
        unix,
    );
    let mut snap = Snapshot {
        updates_check: cfg.updates.check,
        update: update_check::found(cfg.updates.check),
        held,
        closed_dialogs,
        restarted,
        restored_panes,
        open_dialogs,
        answered,
        reverifying: reverifying(store)?,
        owner_asks,
        waiting_runs,
        repo_name: ctx
            .root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default(),
        branch: cfg.repo.default_branch.clone(),
        runtime_ok: runtime.ok,
        runtime_failures: runtime.failures,
        runtime_reason: runtime.reason,
        max_parallel: cfg.scheduler.max_parallel,
        max_waiting: cfg.scheduler.max_waiting,
        issues,
        claims: store.active_claims()?,
        runs,
        all_runs,
        agents,
        inbox: store.inbox(LANE_HUMAN, true, false)?,
        permissions: store.pending_permissions()?,
        questions,
        queue: merge_all
            .iter()
            .filter(|m| !m.state.is_terminal())
            .cloned()
            .collect(),
        events,
        plans,
        config: config_rows(config_text.as_deref().unwrap_or_default()),
        now,
        utc_offset_secs,
        failed_runs,
        blockers,
        deps: store.deps()?,
        review_model: cfg.review.model.clone(),
        review_required: cfg.review.required,
        review_on_labels: cfg.review.on_labels.clone(),
        verify_main_after: cfg.merge.verify_main_after,
        last_runs,
        merged_today: Vec::new(),
        review_of,
        review_rounds,
        needs_you: Vec::new(),
        detail: None,
        pane_preview: None,
        serve: None,
        limits: Some(limits),
        gate_live,
        gates: cfg
            .gates
            .iter()
            .map(|g| GateInfo {
                name: g.name.clone(),
                when: g.when.clone(),
                paths: g.paths.clone(),
            })
            .collect(),
        verdicts,
        changes_rounds,
        uncommitted,
        validations: BTreeMap::new(),
        review_max_rounds: cfg.review.max_rounds,
        extra_rounds,
    };
    // the lock of the loop, or for a pulse without it the age only: a process lookup is a child process on
    // Windows and the snapshot refreshes every few seconds
    let pulse = serve_pulse::read(&ctx.root).ok().flatten();
    let serve = parse_time(&snap.now).map(|now| {
        let state = serve_pulse::liveness(&ctx.root, pulse.as_ref(), now, None);
        let mode = pulse.as_ref().map_or(ServeMode::Dispatch, |p| p.mode);
        LoopInfo {
            pid: pulse.as_ref().map(|p| p.pid),
            workspace_id: pulse.as_ref().and_then(|p| p.workspace_id.clone()),
            pane_id: pulse.as_ref().and_then(|p| p.pane_id.clone()),
            stopping: pulse.as_ref().and_then(|p| p.stopping.clone()),
            ..LoopInfo::new(state, mode)
        }
    });
    snap.set_loop(serve);
    snap.merged_today = merged_today(&snap, merge_all);
    // only the tasks the Queue view can show: the history is never pruned, so not all of it is loaded
    let shown: BTreeSet<IssueId> = snap
        .queue
        .iter()
        .chain(&snap.merged_today)
        .map(|m| m.issue_id.clone())
        .chain(
            snap.issues
                .iter()
                .filter(|i| !matches!(i.status, Status::Done | Status::Cancelled))
                .filter(|i| snap.all_runs.iter().any(|r| r.issue_id == i.id))
                .map(|i| i.id.clone()),
        )
        .collect();
    for id in shown {
        let history = store.validations(Some(&id))?;
        if !history.is_empty() {
            snap.validations.insert(id, history);
        }
    }
    snap.derive();
    Ok(snap)
}

/// The merged items among `all` whose last update falls on the local date of the snapshot, newest first.
fn merged_today(snap: &Snapshot, all: Vec<MergeItem>) -> Vec<MergeItem> {
    let offset = offset_of(snap);
    let Some(today) = parse_time(&snap.now).map(|t| t.to_offset(offset).date()) else {
        return Vec::new();
    };
    let mut out: Vec<MergeItem> = all
        .into_iter()
        .filter(|m| m.state == MergeState::Merged)
        .filter(|m| parse_time(&m.updated_at).is_some_and(|t| t.to_offset(offset).date() == today))
        .collect();
    out.sort_by(|a, b| (&b.updated_at, b.id).cmp(&(&a.updated_at, a.id)));
    out
}

/// Loads the comments and the dependency status of one issue (`Action::LoadDetail`).
pub fn load_detail(ctx: &Ctx, id: &IssueId) -> Result<IssueDetail, AppError> {
    let store = &ctx.store;
    let mut deps = Vec::new();
    for d in store.deps()?.into_iter().filter(|d| &d.issue_id == id) {
        if let Some(issue) = store.get_issue(&d.depends_on)? {
            deps.push((issue.id, issue.status));
        }
    }
    let mut review_comments = Vec::new();
    let reviews = IssueFilter {
        kind: Some(IssueType::Review),
        parent: Some(id.clone()),
        ..IssueFilter::default()
    };
    for review in store.list_issues(&reviews)? {
        review_comments.extend(store.comments(&review.id)?);
    }
    Ok(IssueDetail {
        issue: id.clone(),
        review_comments,
        comments: store.comments(id)?,
        deps,
    })
}
