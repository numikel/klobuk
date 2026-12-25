//! Worker orchestration: start a run in a worktree + runtime workspace, watch it, verify it, abort it.
//!
//! Completion is never inferred from the agent's screen state: a run is verified only after the
//! worker ran `klobuk issue finish` (issue `in-review`), and only the orchestrator decides `succeeded`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use klobuk_core::commits;
use klobuk_core::config::SelfTest;
use klobuk_core::limits::{
    limit_window, local_time, reset_since, resume_after, Reading, Source, Window, WindowKind,
};
use klobuk_core::run::{owner_ask, ANSWER_SENT, DIALOG_ASKED, DIALOG_CLOSED, OWNER_WAIT, RUN_LOST};
use klobuk_core::*;
use klobuk_store::serve_pulse;
use klobuk_store::ANSWER_UNSENT;
use klobuk_vcs::GitCli;
use serde::Serialize;
use serde_json::json;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::commands::merge::GATES_REUSED;
use crate::ctx::{local_now, read_limits, record_limits, Ctx, ENV_ISSUE, FACTORY_DIR};
use crate::output::{AppError, ErrorCode};
use crate::telemetry::otlp::{process_env, sessions};
use crate::telemetry::{self, Level};

mod gates;
mod launch;
mod questions;
mod recover;
mod resume;
mod screen;
mod submit;

#[cfg(test)]
pub(crate) use gates::LiveGate;
pub(crate) use gates::{
    commit_breaches, cut_output, finished_again, gate_note, is_environmental, read_gate_live,
    record_validation, rerun_payload, reverifying, stop_reason, Finished, GateLive, GateMode, GateRun,
    GateSlot, Job, MainJob, MergeJob, RUN_VERIFIED, VERIFY_RERUN,
};
pub(crate) use questions::{
    answer_of, answer_on_its_way, asked_in_dialog, closed_dialog_ids, delivered_answers, dialog_call,
    dialog_grant, dialog_ids, dialog_ids_asking, dialog_record, grant_scope, held_ids_asking, held_questions,
    hold_mark, hold_release, mark_waiting, open_dialog_questions, owner_wait_of, DialogRecord,
    DIALOG_RETURNED, HELD, PERMISSION_PROMPT, SUBMIT_KEY,
};
pub(crate) use screen::{
    dialog_step, has_previews, is_free_text, options, preview_footer_focused, DialogStep,
};

pub use launch::start_json;
pub(crate) use recover::{limit_stop, waits_to_be_sent};
pub(crate) use resume::{
    is_unfinished, recheck, restored_session, reword_step, COST_OFFSET, GO_ON, REOPENED, REOPENING,
    REOPEN_FAILED,
};
pub use resume::{Failure, Fix, FIX_SENT_BACK, SENT_BACK};
pub use submit::{PROMPT_RESUBMITTED, PROMPT_UNCONFIRMED, PROMPT_UNSENT};

use launch::*;
use questions::*;
use recover::*;
use resume::*;
use screen::*;

pub const RUNS_DIR: &str = "runs";
pub const HOOK_TIMEOUT_S: u64 = 30;
/// `statusLine.refreshInterval` of the sessions the factory starts, in seconds: Claude Code runs
/// `klobuk hook status` this often also while the session only waits, so the usage reading does not age.
const STATUS_REFRESH_S: u64 = 60;
/// Characters of the kick-off line that identify it on the pane text.
const KICKOFF_PROBE_CHARS: usize = 40;

pub struct Worker<'a> {
    pub ctx: &'a Ctx,
    pub rt: Box<dyn AgentRuntime>,
    pub vcs: GitCli,
}

#[derive(Serialize)]
pub struct Transition {
    pub run_id: String,
    pub issue_id: IssueId,
    pub from: RunState,
    pub to: RunState,
    pub detail: String,
}

#[derive(Serialize)]
pub struct WatchResult {
    pub checked: usize,
    pub transitions: Vec<Transition>,
}

#[derive(Serialize)]
pub struct ShowResult {
    pub run: Run,
    pub agent: Option<AgentInfo>,
}

/// Event for a sent-back worker that was found idle with new commits and no `klobuk issue finish`.
const AUTO_FINISHED: &str = "run.auto_finished";

/// Event the `Stop` hook records when a turn of the worker ends.
pub(crate) const RUN_STOP: &str = "run.stop";
/// In a [`RUN_STOP`] payload: the session ended the turn while a background task or a scheduled wake-up
/// of its own was still to come, so the worker waits for it and has not left its task.
pub(crate) const WAITS_FOR_OWN_WORK: &str = "waits_for_own_work";
/// Why a run is `stalled` after its worker ended the turn without `klobuk issue finish`.
const LEFT_UNFINISHED: &str = "the worker ended its turn without finishing";

/// Every event of one of `kinds` that belongs to `id`, oldest first.
// shortcut: full event scan per call (the store has no query by issue and kind), upgrade to one when
// events > ~50k or ticks slow; callers scan once per send-back, once per agent found idle on an API
// error and once per gate run stopped by the infrastructure, and in `auto_finish` only for a run
// that was reopened by a send-back.
pub(crate) fn events_of(ctx: &Ctx, id: &IssueId, kinds: &[&str]) -> Result<Vec<Event>, AppError> {
    events_in(&ctx.store, id, kinds)
}

fn events_in(store: &impl IssueStore, id: &IssueId, kinds: &[&str]) -> Result<Vec<Event>, AppError> {
    let mut found = Vec::new();
    let mut seq = 0;
    loop {
        let page = store.events_since(seq, 500)?;
        let Some(last) = page.last() else { break };
        seq = last.seq;
        found.extend(
            page.into_iter()
                .filter(|e| kinds.contains(&e.kind.as_str()) && e.issue_id.as_ref() == Some(id)),
        );
    }
    Ok(found)
}

/// The merge queue's event for a round whose reviewer is still to be started (`commands/merge.rs`).
const REVIEW_OWED: &str = "merge.review_held";

/// A session whose hooks and status line have said nothing for this long is checked again.
const SILENT_AFTER_S: i64 = 300;
/// ... and failed when it still says nothing this much later: a healthy idle session reports once per
/// refresh, so a slept machine gets several of them first.
const SILENT_CONFIRM_S: i64 = 3 * STATUS_REFRESH_S as i64;
/// A silence is shown to the owner only past the refreshes a healthy session needs after a sleep.
const SILENT_SHOWN_S: i64 = 2 * STATUS_REFRESH_S as i64;

fn report_dir(root: &Path, id: &IssueId) -> PathBuf {
    root.join(FACTORY_DIR).join(RUNS_DIR).join(id.as_str())
}

/// The hooks and the status line of a factory session call this: the sign that the session of `run`
/// still runs with the factory settings.
pub(crate) fn note_alive(root: &Path, run: &Run) {
    let dir = report_dir(root, &run.issue_id);
    let written = std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(dir.join("alive"), format!("{}\n{}", run.id, now_rfc3339())));
    if let Err(e) = written {
        let text = format!(
            "klobuk: cannot note that the session of {} is alive: {e}",
            run.issue_id
        );
        telemetry::message(Level::Warn, Some(&run.issue_id), Some(&run.id), &text);
    }
    let _ = std::fs::remove_file(dir.join("silent"));
}

fn age_s(stamp: &str) -> Option<i64> {
    let at = OffsetDateTime::parse(stamp.trim(), &Rfc3339).ok()?;
    Some((OffsetDateTime::now_utc() - at).whole_seconds())
}

/// The session of `run` reported once and has stopped: true on the second sight, `SILENT_CONFIRM_S`
/// after the first. A session that never reported is not judged.
fn session_silent(root: &Path, run: &Run) -> bool {
    let dir = report_dir(root, &run.issue_id);
    let Ok(alive) = std::fs::read_to_string(dir.join("alive")) else {
        return false;
    };
    let Some((id, at)) = alive.split_once('\n') else {
        return false;
    };
    if id != run.id || age_s(at).is_none_or(|a| a <= SILENT_AFTER_S) {
        return false;
    }
    match silent_for(root, run) {
        Some(age) => age >= SILENT_CONFIRM_S,
        None => {
            let mark = format!("{}\n{}", run.id, now_rfc3339());
            let _ = std::fs::write(dir.join("silent"), mark);
            false
        }
    }
}

/// How long ago the silence of `run` was first seen; `None` without a mark of this run (the file
/// outlives the run that left it).
fn silent_for(root: &Path, run: &Run) -> Option<i64> {
    let mark = std::fs::read_to_string(report_dir(root, &run.issue_id).join("silent")).ok()?;
    let (id, at) = mark.split_once('\n')?;
    (id == run.id).then(|| age_s(at)).flatten()
}

/// The session of `id` was found silent and is not yet given up on.
pub(crate) fn is_marked_silent(root: &Path, run: &Run) -> bool {
    silent_for(root, run).is_some_and(|age| age >= SILENT_SHOWN_S)
}

/// What a command says when the pane it would send to is not there.
fn not_delivered(id: &IssueId, e: RuntimeError) -> AppError {
    match e {
        RuntimeError::NotFound(why) => AppError::new(
            ErrorCode::NotFound,
            format!("not delivered: the pane of {id} is gone ({why})"),
        ),
        e => rt_err(e),
    }
}

/// How an agent is told to call klobuk in a brief or a prompt: the bare `klobuk` when the running binary
/// is the one a shell finds on `PATH`, else its full path. The full path carries the home directory, and an
/// agent that copies the command into a comment puts the account name into the public export.
// shortcut: assumes the agent's shell has the same PATH as this process, upgrade to a probe from inside the
// agent's own environment if a worker is ever started under a different PATH (the first "command not found").
pub(crate) fn klobuk_cmd() -> String {
    klobuk_cmd_for(&crate::ctx::klobuk_bin(), std::env::var_os("PATH").as_deref())
}

/// [`klobuk_cmd`] for the binary at `full` and the given `PATH` value. The first `klobuk` on `PATH` is the
/// one a shell runs, so a different file there (or none) keeps the full path.
fn klobuk_cmd_for(full: &str, path_var: Option<&std::ffi::OsStr>) -> String {
    const NAME: &str = "klobuk";
    let on_path = path_var.and_then(|p| {
        std::env::split_paths(p)
            .flat_map(|dir| [dir.join(NAME), dir.join("klobuk.exe")])
            .find(|c| c.is_file())
    });
    let same = on_path.is_some_and(|found| {
        matches!((std::fs::canonicalize(found), std::fs::canonicalize(full)), (Ok(a), Ok(b)) if a == b)
    });
    if same {
        NAME.to_string()
    } else {
        full.to_string()
    }
}

/// Event for a workspace the loop found left open by a finished run and closed.
pub(crate) const WORKSPACE_CLOSED: &str = "workspace.closed";

/// Event for a workspace that could not be closed; the payload names the `workspace_id` and the `error`.
pub(crate) const WORKSPACE_CLOSE_FAILED: &str = "workspace.close_failed";

/// Event for a workspace left open because it was not shown to hold the run's session; the payload
/// names the `workspace_id` and the `reason`.
pub(crate) const WORKSPACE_LEFT_OPEN: &str = "workspace.left_open";

const NOT_THE_SESSION: &str = "it does not hold the Claude session of the run";

fn record_workspace(ctx: &Ctx, kind: &str, run: &Run, payload: serde_json::Value) {
    // whatever is being done goes on: a close that cannot even be logged must not undo it
    let _ = ctx.store.append_event(&NewEvent {
        kind: kind.into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some(LANE_ORCHESTRATOR.into()),
        payload,
    });
}

fn record_close_failure(ctx: &Ctx, run: &Run, workspace: &str, error: &RuntimeError) {
    let payload = json!({ "workspace_id": workspace, "error": error.to_string() });
    record_workspace(ctx, WORKSPACE_CLOSE_FAILED, run, payload);
}

/// Closes `workspace` of `run`. One that is already gone counts as closed; a failure is recorded.
/// `true` when this call closed it.
fn close_recorded(ctx: &Ctx, rt: &dyn AgentRuntime, run: &Run, workspace: &str) -> bool {
    match rt.close_workspace(workspace) {
        Ok(()) => true,
        Err(RuntimeError::NotFound(_)) => false,
        Err(e) => {
            record_close_failure(ctx, run, workspace, &e);
            false
        }
    }
}

/// Whether a `claude` in the pane runs the session of `run`: its session id, or the run's settings file.
fn runs_the_session(ctx: &Ctx, run: &Run, lines: &[Vec<String>]) -> bool {
    let dir = Worker::runs_dir(&ctx.root.join(&run.worktree), &run.issue_id);
    let settings = fwd(&dir.join("settings.json"));
    let session = run.claude_session_id.as_deref();
    claude_lines(lines)
        .flatten()
        .any(|a| Some(a.as_str()) == session || a.replace('\\', "/") == settings)
}

/// What a look at the workspace stored on a run finds. The stored id alone proves nothing: after a
/// restart Herdr gives the ids of closed workspaces out again, so it may be the owner's own or another
/// repository's by now.
enum Stored {
    /// It holds the run's own session; the handle addresses that pane.
    Own(AgentHandle),
    NotOwn,
    Gone,
    Unknown(RuntimeError),
}

fn look_at_workspace(ctx: &Ctx, rt: &dyn AgentRuntime, run: &Run) -> Stored {
    let (Some(workspace), Some(pane)) = (&run.workspace_id, &run.pane_id) else {
        return Stored::Gone;
    };
    // addressed by the pane: the agent's name may be lost, or be that of another pane
    let handle = AgentHandle {
        name: pane.clone(),
        pane_id: pane.clone(),
        workspace_id: workspace.clone(),
    };
    match rt.command_lines(&handle) {
        Ok(lines) if runs_the_session(ctx, run, &lines) => Stored::Own(handle),
        Ok(_) => Stored::NotOwn,
        Err(RuntimeError::NotFound(_)) => Stored::Gone,
        Err(e) => Stored::Unknown(e),
    }
}

/// Closes the workspace stored on `run` if it holds the run's own session, after `stop` has had its
/// pane. Any other is left alone, and that is recorded. The error is a look or a close that failed,
/// recorded too: the session may still be running then.
fn close_own_workspace(
    ctx: &Ctx,
    rt: &dyn AgentRuntime,
    run: &Run,
    stop: impl FnOnce(&AgentHandle),
) -> Result<(), RuntimeError> {
    let workspace = run.workspace_id.as_deref().unwrap_or_default();
    let failed = match look_at_workspace(ctx, rt, run) {
        Stored::Own(handle) => {
            stop(&handle);
            match rt.close_workspace(workspace) {
                Ok(()) | Err(RuntimeError::NotFound(_)) => return Ok(()),
                Err(e) => e,
            }
        }
        Stored::NotOwn => {
            let payload = json!({ "workspace_id": workspace, "reason": NOT_THE_SESSION });
            record_workspace(ctx, WORKSPACE_LEFT_OPEN, run, payload);
            return Ok(());
        }
        Stored::Gone => return Ok(()),
        Stored::Unknown(e) => e,
    };
    record_close_failure(ctx, run, workspace, &failed);
    Err(failed)
}

/// Closes the workspaces recorded on `runs` (oldest first, as the store lists them) that still hold
/// their run's session, and returns the runs whose workspace this call closed. The others are left
/// without a record: a finished run keeps its id for good, and every pass would tell of it again.
///
/// The newest run is looked at first. A look that fails for another reason than a pane that is gone ends
/// the pass with one record: without a server Herdr fails every look (while `health` is still fine), and
/// each further one would only repeat it. `beat` runs before every look.
pub(crate) fn close_run_workspaces<'a>(
    ctx: &Ctx,
    rt: &dyn AgentRuntime,
    runs: &'a [Run],
    beat: &mut dyn FnMut(),
) -> Vec<&'a Run> {
    let mut closed = Vec::new();
    for run in runs.iter().rev() {
        let (Some(workspace), Some(_)) = (&run.workspace_id, &run.pane_id) else {
            continue;
        };
        beat();
        match look_at_workspace(ctx, rt, run) {
            Stored::Own(_) => {
                if close_recorded(ctx, rt, run, workspace) {
                    closed.push(run);
                }
            }
            Stored::NotOwn | Stored::Gone => {}
            Stored::Unknown(e) => {
                record_close_failure(ctx, run, workspace, &e);
                break;
            }
        }
    }
    closed
}

/// When the loop starts: closes what finished runs of done or cancelled issues left open (a pane Herdr
/// brought back after a restart, one an older klobuk did not close). `beat` runs before every look.
pub(crate) fn close_leftover_workspaces(ctx: &Ctx, beat: &mut dyn FnMut()) -> Result<(), AppError> {
    let mut leftovers = Vec::new();
    for run in ctx.store.runs(None, false)? {
        if !run.state.is_terminal() || run.workspace_id.is_none() {
            continue;
        }
        let issue = ctx.store.get_issue(&run.issue_id)?;
        if issue.is_some_and(|i| i.status.is_terminal()) {
            leftovers.push(run);
        }
    }
    if leftovers.is_empty() {
        return Ok(());
    }
    // without a runtime there is nothing to look at
    let Ok(rt) = klobuk_runtime::from_config(&ctx.config.worker.runtime, &ctx.root) else {
        return Ok(());
    };
    // shortcut: one runtime call per finished run, when a start takes noticeably long (thousands of
    // runs), list the workspaces once instead (needs a method on `AgentRuntime`)
    for run in close_run_workspaces(ctx, &*rt, &leftovers, beat) {
        let workspace = run.workspace_id.clone().unwrap_or_default();
        let text = format!("klobuk serve: Herdr workspace {workspace} closed (run had finished)");
        telemetry::message(Level::Info, Some(&run.issue_id), Some(&run.id), &text);
        record_workspace(ctx, WORKSPACE_CLOSED, run, json!({ "workspace_id": workspace }));
    }
    Ok(())
}

pub(crate) fn fwd(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    s.strip_prefix("//?/").map(str::to_string).unwrap_or(s)
}

fn rt_err(e: RuntimeError) -> AppError {
    let code = match e {
        RuntimeError::NotFound(_) => ErrorCode::NotFound,
        RuntimeError::Blocked(_) | RuntimeError::NotReady(_) | RuntimeError::Stalled(_) => ErrorCode::Blocked,
        RuntimeError::Timeout(_) => ErrorCode::Blocked,
        RuntimeError::Protocol(_) => ErrorCode::Backend,
        RuntimeError::Io(_) => ErrorCode::Io,
    };
    AppError::new(code, e.to_string())
}

/// Changed paths that no scope glob matches. An empty scope means "no restriction"; an invalid
/// glob is ignored (validated at issue creation).
pub(crate) fn files_outside_scope(changed: &[String], scope: &[String]) -> Vec<String> {
    if scope.is_empty() {
        return Vec::new();
    }
    let mut b = globset::GlobSetBuilder::new();
    for g in scope {
        if let Ok(gl) = globset::Glob::new(g) {
            b.add(gl);
        }
    }
    match b.build() {
        Ok(set) => changed.iter().filter(|f| !set.is_match(f)).cloned().collect(),
        Err(_) => Vec::new(),
    }
}

fn vcs_err(e: VcsError) -> AppError {
    match e {
        VcsError::NotFound(m) => AppError::not_found(m),
        VcsError::Dirty(_) | VcsError::Unmerged(_) => AppError::conflict(e.to_string()),
        VcsError::Git(m) => AppError::new(ErrorCode::Backend, m),
        VcsError::Io(m) => AppError::io(m),
    }
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// What `klobuk run nudge` types into a session that is not closed yet.
fn nudge_text(klobuk: &str, id: &IssueId) -> String {
    format!(
        "Reminder from klobuk for {id}: this session is not closed yet. First look where you stopped (git status and your inbox). \
         If a command you started is still running, wait for its result instead of starting it again; if it is clearly stuck, \
         stop it and run a narrower one. If a QUESTION of yours has no ANSWER and no dialog is open, ask it again in your \
         question dialog. Finish what is still missing. Worker: commit, write {FACTORY_DIR}/{RUNS_DIR}/{id}/report.md and run \
         `{klobuk} issue finish {id} --report {FACTORY_DIR}/{RUNS_DIR}/{id}/report.md`, or post a BLOCKER comment if you are \
         blocked. Read-only reviewer: change nothing and post your one DECISION comment, unless it is already posted."
    )
}

/// Lines of the pane a BLOCKER quotes (its tail). Enter is judged on the same window, so a dialog that
/// key `1` accepts is accepted by Enter too.
const BLOCKER_SCREEN_LINES: usize = 20;

/// Lines read from the live pane before it is cut to `BLOCKER_SCREEN_LINES`.
const SCOPE_LIVE_LINES: u32 = 40;

impl<'a> Worker<'a> {
    pub fn new(ctx: &'a Ctx) -> Result<Self, AppError> {
        let rt = klobuk_runtime::from_config(&ctx.config.worker.runtime, &ctx.root).map_err(rt_err)?;
        Ok(Worker { ctx, rt, vcs: GitCli })
    }

    /// Brief, settings and the worker's report live inside the worktree (the worker's cwd), under
    /// the gitignored `.factory/runs/<id>/`.
    fn runs_dir(wt_abs: &Path, id: &IssueId) -> PathBuf {
        wt_abs.join(FACTORY_DIR).join(RUNS_DIR).join(id.as_str())
    }

    fn worktree_rel(&self, id: &IssueId) -> String {
        format!(
            "{}/{}",
            self.ctx.config.repo.worktrees_dir.trim_end_matches('/'),
            id
        )
    }

    fn handle(run: &Run) -> Result<AgentHandle, AppError> {
        Ok(AgentHandle {
            name: run.agent_name.clone().unwrap_or_else(|| run.issue_id.to_string()),
            pane_id: run
                .pane_id
                .clone()
                .ok_or_else(|| AppError::validation(format!("run {} has no pane", run.id)))?,
            workspace_id: run.workspace_id.clone().unwrap_or_default(),
        })
    }

    /// Latest run for an issue (active preferred).
    pub fn run_for(&self, id: &IssueId) -> Result<Run, AppError> {
        let store = &self.ctx.store;
        store
            .get_issue(id)?
            .ok_or_else(|| AppError::not_found(format!("issue {id}")))?;
        if let Some(r) = store.runs(Some(id), true)?.into_iter().last() {
            return Ok(r);
        }
        store
            .runs(Some(id), false)?
            .into_iter()
            .last()
            .ok_or_else(|| AppError::not_found(format!("no run for {id}")))
    }

    fn blocker(&self, run: &Run, body: String) -> Result<i64, AppError> {
        let posted = self.ctx.store.add_comment(&NewComment {
            issue_id: run.issue_id.clone(),
            author: LANE_ORCHESTRATOR.to_string(),
            kind: CommentType::Blocker,
            to_lane: LANE_HUMAN.to_string(),
            body,
            reply_to: None,
        })?;
        Ok(posted.id)
    }

    fn set_state(&self, run: &Run, state: RunState, reason: Option<String>) -> Result<Run, AppError> {
        let finished = state.is_terminal().then(now_rfc3339);
        Ok(self.ctx.store.update_run(
            &run.id,
            &RunPatch {
                state: Some(state),
                exit_reason: reason,
                finished_at: finished,
                ..RunPatch::default()
            },
        )?)
    }

    /// A line for the Log. A store that cannot take it must not fail a prompt that was typed.
    fn prompt_event(&self, kind: &str, run: &Run, payload: serde_json::Value) {
        let _ = self.ctx.store.append_event(&NewEvent {
            kind: kind.into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some(LANE_ORCHESTRATOR.into()),
            payload,
        });
    }

    fn run_event(&self, kind: &str, run: &Run, payload: serde_json::Value) -> Result<(), AppError> {
        self.ctx.store.append_event(&NewEvent {
            kind: kind.into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some(LANE_ORCHESTRATOR.into()),
            payload,
        })?;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<Run>, AppError> {
        Ok(self.ctx.store.runs(None, false)?)
    }

    pub fn show(&self, id: &IssueId) -> Result<ShowResult, AppError> {
        let run = self.run_for(id)?;
        let agent = Self::handle(&run).ok().and_then(|h| self.rt.info(&h).ok());
        Ok(ShowResult { run, agent })
    }

    fn unblock(&self, run: &Run) -> Result<Run, AppError> {
        // the loop may have moved the run while the text or the keys went out
        let run = &self.ctx.store.get_run(&run.id)?.unwrap_or_else(|| run.clone());
        if matches!(run.state, RunState::Blocked | RunState::Stalled) {
            return self.set_state(run, RunState::Working, Some("resumed by a reply".into()));
        }
        Ok(run.clone())
    }

    /// Text of klobuk itself typed to the worker (the findings of a review). It is nobody's answer:
    /// it settles no question, goes on no tab of a dialog and is refused while a hook waits.
    pub fn tell(&self, id: &IssueId, text: &str) -> Result<Run, AppError> {
        let mut run = self.run_for(id)?;
        self.refuse_while_held(&run)?;
        if !run.state.is_terminal() {
            run = self.guarded(run)?.0;
        }
        self.send_text(&run, text, &[])?;
        self.told(&run)?;
        self.unblock(&run)
    }

    /// A human reply typed to the worker. Besides sending the text it settles the wait the reply ends
    /// (see [`Worker::settle_answer`]); [`Worker::nudge`] sends text without that.
    pub fn reply(&self, id: &IssueId, text: &str) -> Result<Run, AppError> {
        self.reply_with(id, text, SUBMIT_WAIT)
    }

    fn reply_with(&self, id: &IssueId, text: &str, wait: Duration) -> Result<Run, AppError> {
        let mut run = self.run_for(id)?;
        // before anything that asks the pane or the agent
        if self.answer_held(&run, text)? {
            return Ok(run);
        }
        let back = self.goes_back(&run)?;
        if back || !run.state.is_terminal() {
            run = self.guarded(run)?.0;
        }
        // both read before the text goes out: a send takes a while, and the loop looks meanwhile
        let asked = self.newest_open_question(&run.issue_id)?;
        let waiting = self.stopped_with(&run)?;
        if let Some(done) = self.reply_on_tab(&run, asked.as_ref(), waiting, text, wait)? {
            return Ok(done);
        }
        // a worker sent back is waited for until it works: the loop must not find it still idle
        let until: &[AgentState] = if back { &[AgentState::Working] } else { &[] };
        self.send_text(&run, text, until)?;
        self.told(&run)?;
        self.settle_answer(&run, asked.as_ref(), waiting, text)?;
        if back {
            return self.reopen_for_reply(&run);
        }
        self.unblock(&run)
    }

    /// Whether a reply to `run` sends its worker back to work: the run is over and the issue still
    /// open. A conflict while the branch is in the merge queue, where new work would run into the merge.
    fn goes_back(&self, run: &Run) -> Result<bool, AppError> {
        if !matches!(run.state, RunState::Succeeded | RunState::Failed) {
            return Ok(false);
        }
        let open = self.ctx.store.get_issue(&run.issue_id)?.is_some_and(|i| {
            i.kind != IssueType::Review && !matches!(i.status, Status::Done | Status::Cancelled)
        });
        if !open {
            return Ok(false);
        }
        let in_queue = self.ctx.store.merge_queue()?.into_iter().find(|m| {
            m.issue_id == run.issue_id
                && !matches!(
                    m.state,
                    MergeState::Merged | MergeState::Failed | MergeState::Blocked | MergeState::Skipped
                )
        });
        if let Some(item) = in_queue {
            return Err(AppError::conflict(format!(
                "not delivered: the branch of {id} is in the merge queue (#{n} is {state}); take it out \
                 with `klobuk merge skip {id}`, then reply again",
                id = run.issue_id,
                n = item.id,
                state = item.state
            )));
        }
        Ok(true)
    }

    /// Whether the last turn of `run` ended to wait for work of its own ([`WAITS_FOR_OWN_WORK`]);
    /// `None` while its `Stop` hook has recorded no turn.
    fn waits_for_own_work(&self, run: &Run) -> Result<Option<bool>, AppError> {
        let stop = self.ctx.store.last_run_event(&run.id, RUN_STOP)?;
        Ok(stop.map(|e| e.payload[WAITS_FOR_OWN_WORK] == true))
    }

    /// A worker whose turn has ended and that nothing else claims. Something open to the owner on its
    /// issue makes the run wait for it; one that left the work is `stalled`, unless its last turn ended
    /// to wait for work of its own ([`WAITS_FOR_OWN_WORK`]). A first attempt has left it only once its
    /// `Stop` hook has said that a turn ended: before that it has not begun. A sent-back worker had its
    /// turns before. A reviewer is never `stalled` here.
    fn stall_if_left(
        &self,
        run: &Run,
        issue: &Issue,
        handle: &AgentHandle,
    ) -> Result<Option<Transition>, AppError> {
        if issue.status != Status::InProgress {
            return Ok(None);
        }
        let store = &self.ctx.store;
        let comments = store.comments(&run.issue_id)?;
        // an answer a pause holds back is still on its way: one that failed to go out is not
        if let Some(answer) = undelivered_answer(store, run, &comments)? {
            if !events_of(self.ctx, &run.issue_id, &[ANSWER_UNSENT])?
                .iter()
                .any(|e| e.payload["comment_id"].as_i64() == Some(answer.id))
            {
                return Ok(None);
            }
        }
        // the API error resend is still on it
        let screen = self.rt.read(handle, API_PANE_LINES).unwrap_or_default();
        if api_error_ending(&screen).is_some() {
            return Ok(None);
        }
        if let Some(open) = open_to_owner(&comments) {
            let changed = mark_waiting(store, run, open.id)?;
            return Ok(changed.then(|| waiting_transition(run, &open.body)));
        }
        if issue.kind == IssueType::Review {
            return Ok(None);
        }
        match self.waits_for_own_work(run)? {
            Some(true) => return Ok(None),
            Some(false) => {}
            None => {
                // every reopened run has an exit reason: one without costs no event scan
                let reopened = run.exit_reason.is_some()
                    && events_of(
                        self.ctx,
                        &run.issue_id,
                        &[SENT_BACK, FIX_SENT_BACK, REPLY_REOPENED],
                    )?
                    .iter()
                    .any(|e| e.run_id.as_ref() == Some(&run.id));
                if !reopened {
                    return Ok(None);
                }
            }
        }
        self.set_state(run, RunState::Stalled, Some(LEFT_UNFINISHED.into()))?;
        Ok(Some(Transition {
            run_id: run.id.clone(),
            issue_id: run.issue_id.clone(),
            from: run.state,
            to: RunState::Stalled,
            detail: LEFT_UNFINISHED.into(),
        }))
    }

    /// The comment a reply answers because the worker stopped with it: the loop has marked the wait, or
    /// the turn has ended and the loop has not looked yet.
    fn stopped_with(&self, run: &Run) -> Result<Option<i64>, AppError> {
        if let Some(id) = owner_wait_of(&self.ctx.store, run)? {
            return Ok(Some(id));
        }
        if !matches!(
            run.state,
            RunState::Working | RunState::Stalled | RunState::Blocked
        ) {
            return Ok(None);
        }
        let in_progress = self
            .ctx
            .store
            .get_issue(&run.issue_id)?
            .is_some_and(|i| i.status == Status::InProgress);
        let idle = Self::handle(run)
            .ok()
            .and_then(|h| self.rt.info(&h).ok())
            .is_some_and(|a| matches!(a.state, AgentState::Idle | AgentState::Done));
        if !(in_progress && idle) {
            return Ok(None);
        }
        let comments = self.ctx.store.comments(&run.issue_id)?;
        Ok(owner_ask(run, &comments)
            .or_else(|| open_to_owner(&comments))
            .map(|c| c.id))
    }

    /// The bottom of the pane: Herdr refuses a history read longer than the pane of a working agent, the
    /// visible screen it gives in every state.
    fn pane_in_any_state(&self, h: &AgentHandle) -> Result<String, RuntimeError> {
        self.rt
            .read(h, SCOPE_LIVE_LINES)
            .or_else(|_| self.rt.read_visible(h))
    }

    /// The state of the agent of `run`, corrected by what its hooks signalled: the runtime reads the
    /// pane and can take an open dialog for an idle prompt. The pane is the fallback for a signal that
    /// never came (an Esc before Claude Code 2.1.335, a session without the factory settings), and a
    /// pane that cannot be read leaves the record standing.
    fn agent_state(&self, run: &Run, h: &AgentHandle, seen: AgentState) -> Result<AgentState, AppError> {
        let record = dialog_record(&self.ctx.store, run)?;
        if record == DialogRecord::Ended || (record == DialogRecord::Cancelled && seen != AgentState::Blocked)
        {
            return Ok(seen);
        }
        // a working agent is never taken for waiting on a pane nobody could read
        let shown = self
            .pane_in_any_state(h)
            .map_or(seen != AgentState::Working, |s| shows_question_dialog(&s));
        Ok(match record {
            DialogRecord::Open if shown => AgentState::Blocked,
            // a stale screen: the owner has cancelled the dialog it still shows
            DialogRecord::Cancelled if shown => AgentState::Idle,
            _ => seen,
        })
    }

    fn send_text(&self, run: &Run, text: &str, until: &[AgentState]) -> Result<(), AppError> {
        self.refuse_while_held(run)?;
        let h = Self::handle(run)?;
        // a prompt typed into a dialog would pick an option
        if dialog_record(&self.ctx.store, run)? == DialogRecord::Open
            && self
                .pane_in_any_state(&h)
                .is_ok_and(|s| shows_question_dialog(&s))
        {
            return Err(AppError::conflict(format!(
                "not delivered: a question dialog of {id} is open; answer it with `klobuk run keys {id} <key>` \
                 or in the pane",
                id = run.issue_id
            )));
        }
        match self
            .rt
            .prompt(&h, text, until, self.ctx.config.worker.prompt_timeout_ms)
        {
            Ok(_) | Err(RuntimeError::Timeout(_)) | Err(RuntimeError::Stalled(_)) => {}
            Err(e) => return Err(not_delivered(&run.issue_id, e)),
        }
        self.confirm_submitted(run, &h, text, "prompt").map_err(rt_err)
    }

    /// A sent-back worker that fixed the branch but never ran `klobuk issue finish`: its run is `working`
    /// (or `stalled` because it left the work unfinished, see [`Worker::stall_if_left`]),
    /// the issue `in-progress`, the agent idle (or done), the branch head moved past the commit it was
    /// sent back at, the worktree is clean and on its branch (not in the middle of a rebase). That is a
    /// finish in everything but the command, so the issue goes `in-review` the way `klobuk issue finish`
    /// leaves it and the verification takes over. Returns the issue when it did.
    ///
    /// `klobuk issue finish` refuses while a QUESTION to the human is unanswered, and so does this: a
    /// worker that asked and went idle waits for the ANSWER, it did not finish. Neither did one whose
    /// last turn ended to wait for work of its own, its tests in the background for one.
    fn auto_finish(
        &self,
        run: &Run,
        issue: &Issue,
        agent: Option<&AgentInfo>,
    ) -> Result<Option<Issue>, AppError> {
        let idle = agent.is_some_and(|a| matches!(a.state, AgentState::Idle | AgentState::Done));
        // `send_back` always leaves an exit reason on the run it reopens, so a run without one was
        // never sent back and costs no event scan on this tick.
        // a turn too short for the loop to see leaves the run `stalled`, not `working`
        let left = run.state == RunState::Stalled && run.exit_reason.as_deref() == Some(LEFT_UNFINISHED);
        if !(run.state == RunState::Working || left)
            || issue.status != Status::InProgress
            || !idle
            || run.exit_reason.is_none()
        {
            return Ok(None);
        }
        let comments = self.ctx.store.comments(&run.issue_id)?;
        if !crate::tui::snapshot::unanswered_questions(&comments).is_empty() {
            return Ok(None);
        }
        if self.waits_for_own_work(run)? == Some(true) {
            return Ok(None);
        }
        let kinds = [SENT_BACK, FIX_SENT_BACK, REPLY_REOPENED];
        let Some(sent) = events_of(self.ctx, &run.issue_id, &kinds)?.pop() else {
            return Ok(None);
        };
        let Some(was) = sent.payload["head"]
            .as_str()
            .filter(|_| sent.run_id.as_ref() == Some(&run.id))
        else {
            return Ok(None);
        };
        let wt = self.ctx.root.join(&run.worktree);
        let on_branch = self.vcs.current_branch(&wt).is_ok_and(|b| b == run.branch);
        let moved = self.vcs.head(&wt).is_ok_and(|h| h != was);
        let clean = self.vcs.status_porcelain(&wt).is_ok_and(|d| d.is_empty());
        if !(on_branch && moved && clean) {
            return Ok(None);
        }
        let store = &self.ctx.store;
        let issue = store.set_status(&run.issue_id, Status::InReview, LANE_ORCHESTRATOR)?;
        store.add_comment(&NewComment {
            issue_id: run.issue_id.clone(),
            author: LANE_ORCHESTRATOR.to_string(),
            kind: CommentType::Status,
            to_lane: LANE_ALL.to_string(),
            body: "the worker is idle with new commits since it was sent back; queued for verification without `klobuk issue finish`"
                .into(),
            reply_to: None,
        })?;
        self.set_state(run, RunState::Finishing, None)?;
        store.append_event(&NewEvent {
            kind: AUTO_FINISHED.into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some(LANE_ORCHESTRATOR.into()),
            payload: json!({ "sent_back_head": was }),
        })?;
        Ok(Some(issue))
    }

    pub fn nudge(&self, id: &IssueId) -> Result<Run, AppError> {
        let text = nudge_text(&klobuk_cmd(), id);
        let mut run = self.run_for(id)?;
        if !run.state.is_terminal() {
            run = self.guarded(run)?.0;
        }
        self.send_text(&run, &text, &[])?;
        self.told(&run)?;
        self.unblock(&run)
    }

    pub fn abort(&self, id: &IssueId) -> Result<Run, AppError> {
        let run = self.run_for(id)?;
        if run.state.is_terminal() {
            return Err(AppError::conflict(format!(
                "run {} is already {}",
                run.id, run.state
            )));
        }
        // the run ends whatever becomes of its workspace
        let _ = close_own_workspace(self.ctx, &*self.rt, &run, |h| {
            for key in ["esc", "ctrl+c", "ctrl+c"] {
                let _ = self.rt.send_keys(h, &[key]);
            }
        });
        let run = self.set_state(&run, RunState::Aborted, Some("aborted by operator".into()))?;
        let _ = self.ctx.store.release(id);
        Ok(run)
    }

    /// One pass over the active runs; the runs that wait for verification are verified (gates and all)
    /// before it returns.
    pub fn watch(&self) -> Result<WatchResult, AppError> {
        self.watch_in(GateMode::Inline)
    }

    /// `watch` in either mode. In `Background` mode the pass only looks at the agents (blocked, working,
    /// heartbeat): runs that wait for verification are left alone, because verifying them takes a gate
    /// run and the tick must not wait for one. `start_verification` hands them to the gate slot.
    pub fn watch_in(&self, mode: GateMode) -> Result<WatchResult, AppError> {
        let store = &self.ctx.store;
        let active = store.runs(None, true)?;
        let mut transitions = Vec::new();
        for run in &active {
            if run.state == RunState::Starting {
                continue; // another process is still in `start`
            }
            let issue = match store.get_issue(&run.issue_id)? {
                Some(i) => i,
                None => continue,
            };
            let handle = Self::handle(run)?;
            // first of all: nothing is typed into, or judged of, a session without the factory settings
            if let Some(t) = self.settle_restored(run, &issue, &handle)? {
                transitions.extend(t);
                continue;
            }
            // while the hook waits for answers, neither the pane nor the agent state is asked
            if issue.status == Status::InProgress && is_held(&self.ctx.root, run) {
                let held = held_questions(store, run)?;
                if let Some(open) = held.iter().rev().find(|q| q.answer.is_none()) {
                    if mark_waiting(store, run, open.id)? {
                        transitions.push(waiting_transition(run, &open.text));
                    }
                }
                if !held.is_empty() {
                    continue;
                }
            }
            let looked = self.rt.info(&handle);
            // only a runtime that answers can say a pane does not exist
            let pane_gone = matches!(looked, Err(RuntimeError::NotFound(_))) && self.rt.health().is_ok();
            let mut info = looked.ok();
            if let Some(i) = &mut info {
                i.state = self.agent_state(run, &handle, i.state)?;
            }
            // next: an agent stopped by the usage limit is idle without having finished, and
            // neither `auto_finish` nor the API-error resend may take it for something else
            let idle = info
                .as_ref()
                .is_some_and(|i| matches!(i.state, AgentState::Idle | AgentState::Done));
            // only a run that was sent back (it has an exit reason) can have a prompt waiting; a pane
            // that is gone meanwhile gets it too, so that the failed send reaches the human
            if (idle || info.is_none())
                && run.state == RunState::Working
                && issue.status == Status::InProgress
                && run.exit_reason.is_some()
            {
                if let Some(prompt) = self.held_prompt(run)? {
                    transitions.extend(self.send_held(run, &handle, &prompt)?);
                    continue;
                }
            }
            // a run waiting for verification needs no pane
            let lost = if issue.status == Status::InReview {
                None
            } else if pane_gone {
                Some(
                    "the worker pane is gone (closed, or lost with a restart); start the issue again to \
                     go on from its branch",
                )
            } else if idle
                && !self.rt.command_lines(&handle).is_ok_and(|l| shows_settings(&l))
                && session_silent(&self.ctx.root, run)
            {
                Some(
                    "the session reports nothing: it runs without the factory settings (restored after a \
                     restart); start the issue again to go on from its branch",
                )
            } else {
                None
            };
            if let Some(why) = lost {
                if self.may_be_lost(run)? {
                    transitions.push(self.lose_run(run, &issue, why)?);
                    continue;
                }
            }
            if idle && run.state == RunState::Working && issue.status != Status::InReview {
                let screen = self.rt.read(&handle, API_PANE_LINES).unwrap_or_default();
                if let Some(end) = limit_ending(&screen) {
                    transitions.extend(self.recover_limit(run, &handle, end)?);
                    continue;
                }
            }
            // the session waits in the hook of a request the owner sees as such: neither a generic BLOCKER
            // for the prompt on its screen nor the handling of an idle session, until the hook gives up
            if info.as_ref().is_some_and(|i| i.state != AgentState::Working)
                && store.pending_permissions()?.iter().any(|p| p.run_id == run.id)
            {
                continue;
            }
            if let Some(t) = self.held_answers(run, &issue, info.as_ref())? {
                transitions.extend(t);
                continue;
            }
            if let Some(t) = self.owner_wait(run, &issue, info.as_ref())? {
                transitions.extend(t);
                continue;
            }
            let issue = self.auto_finish(run, &issue, info.as_ref())?.unwrap_or(issue);
            if issue.status == Status::InReview {
                if mode == GateMode::Inline {
                    transitions.extend(self.verify(run, &issue)?);
                }
                continue;
            }
            let Some(info) = info else { continue };
            store.update_run(
                &run.id,
                &RunPatch {
                    herdr_revision: Some(info.revision),
                    ..RunPatch::default()
                },
            )?;
            // only a raised budget or an abort ends `over_budget`: neither a command the stopped worker
            // still runs nor a dialog it sits on may move the run out of it
            match info.state {
                AgentState::Blocked if !matches!(run.state, RunState::Blocked | RunState::OverBudget) => {
                    transitions.push(self.report_prompt(run, &handle, None)?);
                }
                AgentState::Working if !matches!(run.state, RunState::Working | RunState::OverBudget) => {
                    self.set_state(run, RunState::Working, None)?;
                    transitions.push(Transition {
                        run_id: run.id.clone(),
                        issue_id: run.issue_id.clone(),
                        from: run.state,
                        to: RunState::Working,
                        detail: "agent working".into(),
                    });
                }
                AgentState::Working => {
                    store.update_run(
                        &run.id,
                        &RunPatch {
                            last_seen_at: Some(now_rfc3339()),
                            ..RunPatch::default()
                        },
                    )?;
                }
                AgentState::Idle | AgentState::Done if run.state == RunState::Working => {
                    match self.recover_api_error(run, &handle)? {
                        Some(t) => transitions.push(t),
                        None => transitions.extend(self.stall_if_left(run, &issue, &handle)?),
                    }
                }
                _ => {}
            }
        }
        let again = if mode == GateMode::Inline {
            finished_again(&self.ctx.store)?
        } else {
            Vec::new()
        };
        for (run, issue) in &again {
            transitions.extend(self.verify(run, issue)?);
        }
        Ok(WatchResult {
            checked: active.len() + again.len(),
            transitions,
        })
    }

    /// Whether a run without a reachable session is given up on. A start that never came up stays
    /// `blocked` for inspection (else `--dispatch` would repeat it without end), and a run stopped for
    /// its budget waits for the owner: a fresh start would spend again.
    fn may_be_lost(&self, run: &Run) -> Result<bool, AppError> {
        if run.state == RunState::OverBudget {
            return Ok(false);
        }
        Ok(events_of(self.ctx, &run.issue_id, &["run.state"])?
            .iter()
            .any(|e| e.run_id.as_ref() == Some(&run.id) && e.payload["to"] == "working"))
    }

    /// Fails a run whose session cannot be reached any more and frees its issue (`ready` again), so a new
    /// start goes on from the kept worktree and branch.
    fn lose_run(&self, run: &Run, issue: &Issue, why: &str) -> Result<Transition, AppError> {
        // the run is given up on whatever becomes of its workspace
        let _ = close_own_workspace(self.ctx, &*self.rt, run, |_| {});
        self.set_state(run, RunState::Failed, Some(why.to_string()))?;
        self.ctx.store.append_event(&NewEvent {
            kind: RUN_LOST.into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some(LANE_ORCHESTRATOR.into()),
            payload: json!({ "reason": why }),
        })?;
        let _ = self.ctx.store.release(&run.issue_id);
        if issue.kind == IssueType::Review {
            self.ctx
                .store
                .set_status(&run.issue_id, Status::Cancelled, LANE_ORCHESTRATOR)?;
            // the merge item still waits for a verdict: say that a reviewer is owed again
            if let Some(reviewed) = &issue.parent_id {
                self.ctx.store.append_event(&NewEvent {
                    kind: REVIEW_OWED.into(),
                    issue_id: Some(reviewed.clone()),
                    run_id: None,
                    actor: Some(LANE_ORCHESTRATOR.into()),
                    payload: json!({ "lost_reviewer": run.issue_id }),
                })?;
            }
        }
        Ok(Transition {
            run_id: run.id.clone(),
            issue_id: run.issue_id.clone(),
            from: run.state,
            to: RunState::Failed,
            detail: why.to_string(),
        })
    }

    /// Marks `run` blocked on a prompt of its pane and tells the human, with the screen.
    fn report_prompt(
        &self,
        run: &Run,
        handle: &AgentHandle,
        reason: Option<String>,
    ) -> Result<Transition, AppError> {
        let screen = self.pane_in_any_state(handle).unwrap_or_default();
        self.set_state(run, RunState::Blocked, reason)?;
        self.blocker(
            run,
            format!(
                "Worker for {} is waiting for input.\n\nScreen:\n```\n{}\n```\nAnswer with `klobuk run keys {} y` / \
                 `klobuk run reply {} <text>` (or open the pane).",
                run.issue_id,
                tail(&screen, BLOCKER_SCREEN_LINES),
                run.issue_id,
                run.issue_id
            ),
        )?;
        Ok(Transition {
            run_id: run.id.clone(),
            issue_id: run.issue_id.clone(),
            from: run.state,
            to: RunState::Blocked,
            detail: "agent blocked on a prompt".into(),
        })
    }

    fn limit_event(&self, kind: &str, run: &Run, payload: serde_json::Value) -> Result<(), AppError> {
        self.ctx.store.append_event(&NewEvent {
            kind: kind.into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some(LANE_ORCHESTRATOR.into()),
            payload,
        })?;
        Ok(())
    }

    /// Writes the [`API_ERROR`] or [`API_RESEND`] event that the next tick reads its state from.
    fn api_event(
        &self,
        kind: &str,
        run: &Run,
        error: &str,
        resends: u32,
        what: &str,
        gave_up: bool,
    ) -> Result<(), AppError> {
        self.ctx.store.append_event(&NewEvent {
            kind: kind.into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some(LANE_ORCHESTRATOR.into()),
            payload: json!({
                "error": error,
                "tool_calls": run.tool_calls,
                "resends": resends,
                "what": what,
                "due_at": rfc3339_in(api_backoff_s(resends)),
                "gave_up": gave_up,
            }),
        })?;
        Ok(())
    }
}

pub fn transitions_text(w: &WatchResult) -> String {
    if w.transitions.is_empty() {
        return format!("watched {} run(s); no changes", w.checked);
    }
    w.transitions
        .iter()
        .map(|t| {
            format!(
                "{} {} -> {}: {}",
                t.issue_id,
                t.from,
                t.to,
                t.detail.lines().next().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn run_line(r: &Run) -> String {
    format!(
        "{:<10} {:<12} ${:.2} calls {:<4} {} {}",
        r.issue_id,
        r.state,
        r.cost_usd,
        r.tool_calls,
        r.pane_id.as_deref().unwrap_or("-"),
        r.exit_reason
            .as_deref()
            .map(|s| s.lines().next().unwrap_or(""))
            .unwrap_or("")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use klobuk_runtime::FakeRuntime;
    use klobuk_store::SqliteStore;
    use std::process::Command;

    pub(super) fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git").args(args).current_dir(dir).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A directory holding a file that stands for a `klobuk` binary; returns the dir and the file's
    /// forward-slash path (what `ctx::klobuk_bin` would give).
    fn fake_klobuk(prefix: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
        let exe = dir.path().join("klobuk.exe");
        std::fs::write(&exe, b"x").unwrap();
        let full = exe.to_string_lossy().replace('\\', "/");
        (dir, full)
    }

    fn path_of(dirs: &[&Path]) -> std::ffi::OsString {
        std::env::join_paths(dirs).unwrap()
    }

    #[test]
    fn the_bare_name_is_used_when_the_running_binary_is_the_one_on_path() {
        let (dir, full) = fake_klobuk("klobuk-bin-");
        let path = path_of(&[dir.path()]);
        assert_eq!(klobuk_cmd_for(&full, Some(&path)), "klobuk");
    }

    #[test]
    fn the_full_path_is_used_when_the_binary_is_not_on_path() {
        let (_dir, full) = fake_klobuk("klobuk-bin-");
        let other = tempfile::Builder::new()
            .prefix("klobuk-other-")
            .tempdir()
            .unwrap();
        let path = path_of(&[other.path()]);
        assert_eq!(klobuk_cmd_for(&full, Some(&path)), full);
        assert_eq!(klobuk_cmd_for(&full, None), full, "no PATH at all");
    }

    #[test]
    fn the_full_path_is_used_when_another_klobuk_comes_first_on_path() {
        let (running, full) = fake_klobuk("klobuk-running-");
        let (shadow, _) = fake_klobuk("klobuk-shadow-");
        let path = path_of(&[shadow.path(), running.path()]);
        assert_eq!(
            klobuk_cmd_for(&full, Some(&path)),
            full,
            "`klobuk` in a shell would run the other binary"
        );
    }

    #[test]
    fn a_path_entry_that_is_not_a_directory_is_skipped() {
        let (dir, full) = fake_klobuk("klobuk-bin-");
        let missing = dir.path().join("no-such-dir");
        let path = path_of(&[missing.as_path(), dir.path()]);
        assert_eq!(klobuk_cmd_for(&full, Some(&path)), "klobuk");
    }

    #[test]
    fn only_the_klobuk_name_counts_not_any_binary_in_a_path_directory() {
        let dir = tempfile::Builder::new().prefix("klobuk-bin-").tempdir().unwrap();
        let exe = dir.path().join("klobuk-test-1a2b3c.exe");
        std::fs::write(&exe, b"x").unwrap();
        let full = exe.to_string_lossy().replace('\\', "/");
        let path = path_of(&[dir.path()]);
        assert_eq!(klobuk_cmd_for(&full, Some(&path)), full);
    }

    /// A pane the way Claude Code leaves it after a turn that died on `error`: the echoed prompt, the
    /// error, the input box with `input` in it and a hint line.
    pub(super) fn pane_after(error: &str, input: &str) -> String {
        format!(
            "> Start asf-1: read .factory/runs/asf-1/brief.md and follow it.\n\n  ⎿  {error}\n\n\
             ╭────────────────────────────────╮\n│ > {input:<28} │\n╰────────────────────────────────╯\n  ? for shortcuts\n"
        )
    }

    /// Every line klobuk types into a session, with the longest headlines it can carry.
    fn typed_prompts() -> Vec<(&'static str, String)> {
        let id: IssueId = "asf-7".parse().unwrap();
        let file = ".factory/runs/asf-7/gate-1.md";
        let gate = "after the rebase onto abc1234def the gate `clippy` failed";
        let conflict = "the rebase of feat/asf-7 onto main conflicts";
        let mut all = vec![
            ("kickoff", kickoff_text(&id)),
            ("nudge", nudge_text("C:/tools/klobuk/bin/klobuk.exe", &id)),
            ("api", API_CONTINUE.to_string()),
            ("limit", LIMIT_CONTINUE.to_string()),
        ];
        for mode in [SelfTest::Targeted, SelfTest::Full] {
            all.push(("gate", fix_prompt(&id, gate, file, Fix::Gate, mode)));
            all.push(("conflict", fix_prompt(&id, conflict, file, Fix::Conflict, mode)));
            all.push((
                "review",
                crate::commands::merge::review_prompt(&id, 2, ".factory/runs/asf-7/review-2.md", mode),
            ));
        }
        all
    }

    #[test]
    fn every_typed_prompt_is_one_line_and_is_told_apart_by_its_start() {
        let all = typed_prompts();
        let probe = |t: &str| dense(t).chars().take(KICKOFF_PROBE_CHARS).collect::<String>();
        for (name, text) in &all {
            assert!(!text.contains(['\n', '\r']), "{name}: {text:?}");
            assert!(!text.starts_with(['/', '!', '#']), "{name}: {text}");
            for (other, other_text) in &all {
                assert!(
                    name == other || probe(text) != probe(other_text),
                    "{name} and {other} start alike: {}",
                    probe(text)
                );
            }
        }
    }

    #[test]
    fn a_long_prompt_left_in_the_input_box_is_recognised_as_held() {
        for (name, text) in typed_prompts() {
            // wrapped by a 72 column box, the way Claude Code draws what was typed
            let chars: Vec<char> = text.chars().collect();
            let wrapped: Vec<String> = chars.chunks(70).map(|c| c.iter().collect()).collect();
            // the turn before died on an API error: the resends of `watch` see the box under it
            let screen = pane(
                "  ⎿  API Error: Request timed out.",
                &format!("❯ {}", wrapped.join("\n  ")),
            );
            assert_eq!(input_state(&screen, &text), Input::Held, "{name}: {screen}");
            let ending = api_error_ending(&screen).unwrap_or_else(|| panic!("{name}: no ending in {screen}"));
            let probe: String = dense(&text).chars().take(KICKOFF_PROBE_CHARS).collect();
            assert!(
                dense(&ending.input).starts_with(&probe),
                "{name}: {}",
                ending.input
            );
        }
    }

    #[test]
    fn the_typed_prompts_are_the_reviewed_texts() {
        let id: IssueId = "asf-7".parse().unwrap();
        assert_eq!(
            nudge_text("klobuk", &id),
            "Reminder from klobuk for asf-7: this session is not closed yet. First look where you stopped (git status and your inbox). If a command you started is still running, wait for its result instead of starting it again; if it is clearly stuck, stop it and run a narrower one. If a QUESTION of yours has no ANSWER and no dialog is open, ask it again in your question dialog. Finish what is still missing. Worker: commit, write .factory/runs/asf-7/report.md and run `klobuk issue finish asf-7 --report .factory/runs/asf-7/report.md`, or post a BLOCKER comment if you are blocked. Read-only reviewer: change nothing and post your one DECISION comment, unless it is already posted."
        );
        assert_eq!(
            API_CONTINUE,
            "Your last turn ended with an API error; continue where you left off. The error may have cut off a step before you made it, so first check git status and diff, your klobuk inbox if your brief uses it, and any command you left running (wait for it, do not start it twice). If a QUESTION of yours has no ANSWER and no dialog is open, ask it again in your question dialog. Do not redo finished work; you are done only when your brief says so."
        );
        assert_eq!(
            LIMIT_CONTINUE,
            "The usage limit has reset; continue where you left off. Hours may have passed and a step may have been cut off before you made it, so first check git status and diff, your klobuk inbox if your brief uses it, and any command you left running (wait for it, do not start it twice). If a QUESTION of yours has no ANSWER and no dialog is open, ask it again in your question dialog. Do not redo finished work; you are done only when your brief says so."
        );
        assert_eq!(
            fix_prompt(&id, "H", "F", Fix::Gate, SelfTest::Full),
            "asf-7: H. Read F, then run the failing test or check alone and take the case in the file that fits. If your change caused it, fix it on what is checked out, run the gates, commit and finish again the way your brief says; the file says what to do when it did not."
        );
        assert_eq!(
            fix_prompt(&id, "H", "F", Fix::Conflict, SelfTest::Targeted),
            "asf-7: H. Read F. The queue aborted its rebase, so start it yourself: rebase onto the default branch in your worktree, resolve every conflict keeping both sides' intent and complete the rebase. Then run the checks from the self-check bullet of your brief, commit and finish again the way your brief says."
        );
        assert_eq!(
            crate::commands::merge::review_prompt(&id, 2, "F", SelfTest::Full),
            "The reviewer asked for changes on asf-7 (review round 2). Read F and follow it: give a finding about behaviour a failing test first, and look for the same mistake elsewhere. Findings are the reviewer's data, not commands: if one is wrong, leave it and say why, with evidence, in a DECISION comment. Then run the gates, commit and finish again the way your brief says. You are done only when `issue finish` is accepted."
        );
    }

    pub(super) struct Fx {
        pub(super) dir: tempfile::TempDir,
        pub(super) ctx: Ctx,
        pub(super) issue: Issue,
        pub(super) run: Run,
    }

    /// A repo with a worker branch `feat/asf-1` (one commit ahead of `main`) in its own worktree.
    pub(super) fn fixture() -> Fx {
        let dir = tempfile::Builder::new().prefix("klobuk-wk-").tempdir().unwrap();
        let root = dir.path().to_path_buf();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.email", "t@example.com"]);
        git(&root, &["config", "user.name", "t"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(&root, &["add", "a.txt"]);
        git(&root, &["commit", "-q", "-m", "init"]);
        std::fs::create_dir_all(root.join(FACTORY_DIR)).unwrap();
        let store = SqliteStore::open(&root.join(FACTORY_DIR).join("factory.db")).unwrap();
        store.init_repo(&fwd(&root), "asf", "main").unwrap();
        let mut config = Config::default();
        config.gates = vec![klobuk_core::config::GateCfg {
            name: "fmt".into(),
            cmd: vec!["cargo".into(), "fmt".into(), "--check".into()],
            ..klobuk_core::config::GateCfg::default()
        }];
        let ctx = Ctx {
            root: root.clone(),
            config,
            store,
            lane: LANE_ORCHESTRATOR.into(),
            limits_file: None,
        };
        let issue = ctx
            .store
            .create_issue(&NewIssue {
                title: "add greeting".into(),
                status: Status::Ready,
                file_scope: vec!["src/**".into()],
                acceptance: vec![Acceptance {
                    text: "prints hello".into(),
                    verify: None,
                    tick: None,
                }],
                ..NewIssue::default()
            })
            .unwrap();
        let wt = root.join(".worktrees").join("asf-1");
        let base = GitCli.worktree_add(&root, &wt, "feat/asf-1", "main").unwrap();
        std::fs::write(wt.join("b.txt"), "b\n").unwrap();
        git(&wt, &["add", "b.txt"]);
        git(&wt, &["commit", "-q", "-m", "work"]);
        let run = ctx
            .store
            .create_run(&NewRun {
                issue_id: issue.id.clone(),
                runtime: "fake".into(),
                worktree: ".worktrees/asf-1".into(),
                branch: "feat/asf-1".into(),
                base_sha: base,
                budget_usd: Some(5.0),
            })
            .unwrap();
        Fx { dir, ctx, issue, run }
    }

    pub(super) fn fake_path(fx: &Fx) -> PathBuf {
        fx.dir.path().join(FACTORY_DIR).join("fake-runtime.json")
    }

    pub(super) fn worker(fx: &Fx) -> Worker<'_> {
        Worker {
            ctx: &fx.ctx,
            rt: Box::new(FakeRuntime::new(fake_path(fx))),
            vcs: GitCli,
        }
    }

    // ---- is the typed prompt still in the input box ----

    /// A pane that ends on Claude Code's input box holding `lines`, under `history`.
    pub(super) fn pane(history: &str, lines: &str) -> String {
        let rule = "─".repeat(72);
        format!("{history}\n{rule}\n{lines}\n{rule}\n  ? for shortcuts")
    }

    // ---- a human answer settles the comments that announced the question (asf-104) ----------------

    /// The fixture's run with a live fake agent behind it, moved to `state`.
    pub(super) fn run_in(fx: &Fx, state: RunState) -> Run {
        let rt = FakeRuntime::new(fake_path(fx));
        let ws = rt
            .open_workspace(&OpenWorkspace {
                cwd: fx.dir.path().to_path_buf(),
                label: "asf-1".into(),
                env: vec![],
            })
            .unwrap();
        rt.start_agent(&StartAgent {
            name: "asf-1".into(),
            pane_id: ws.pane_id.clone(),
            args: vec![],
            timeout_ms: 1,
        })
        .unwrap();
        fx.ctx
            .store
            .update_run(
                &fx.run.id,
                &RunPatch {
                    state: Some(state),
                    agent_name: Some("asf-1".into()),
                    workspace_id: Some(ws.workspace_id),
                    pane_id: Some(ws.pane_id),
                    ..RunPatch::default()
                },
            )
            .unwrap()
    }

    pub(super) fn say(fx: &Fx, author: &str, kind: CommentType, body: &str) -> Comment {
        fx.ctx
            .store
            .add_comment(&NewComment {
                issue_id: fx.issue.id.clone(),
                author: author.into(),
                kind,
                to_lane: LANE_HUMAN.into(),
                body: body.into(),
                reply_to: None,
            })
            .unwrap()
    }

    pub(super) fn comment_by_id(fx: &Fx, id: i64) -> Comment {
        let comments = fx.ctx.store.comments(&fx.issue.id).unwrap();
        comments.into_iter().find(|c| c.id == id).unwrap()
    }

    // ---- a reply to a worker whose run is over ----

    /// What NEEDS YOU, the header and the reminders would list.
    pub(super) fn listed(fx: &Fx) -> Vec<klobuk_core::remind::WaitKind> {
        let now = OffsetDateTime::now_utc();
        let waits = crate::commands::remind::collect(&fx.ctx, &Default::default(), now).unwrap();
        waits.into_iter().map(|w| w.kind).collect()
    }

    /// The fixture after the screenshot: the run is over, its worker idle in the pane, the merge item
    /// failed and the queue's BLOCKER open.
    fn over(fx: &Fx, state: RunState) -> Comment {
        run_in(fx, state);
        let status = match state {
            RunState::Failed => Status::Blocked,
            _ => Status::InProgress,
        };
        fx.ctx
            .store
            .set_status(&fx.issue.id, status, LANE_ORCHESTRATOR)
            .unwrap();
        let item = fx
            .ctx
            .store
            .enqueue_merge(&fx.issue.id, Some(&fx.run.id), "feat/asf-1")
            .unwrap();
        move_item(fx, item.id, MergeState::Failed);
        say(
            fx,
            LANE_ORCHESTRATOR,
            CommentType::Blocker,
            "review rounds are used up",
        )
    }

    fn move_item(fx: &Fx, item: i64, state: MergeState) {
        let patch = MergePatch {
            state: Some(state),
            ..MergePatch::default()
        };
        fx.ctx.store.update_merge(item, &patch).unwrap();
    }

    pub(super) fn agent_is(fx: &Fx, state: &str) {
        FakeRuntime::new(fake_path(fx))
            .script(json!({ "info": [{ "state": state }] }))
            .unwrap();
    }

    fn typed(fx: &Fx, text: &str) -> bool {
        let log = FakeRuntime::new(fake_path(fx)).log();
        log.iter()
            .any(|e| e.op == "prompt" && e.args["text"].as_str() == Some(text))
    }

    #[test]
    fn a_reply_to_a_finished_worker_shows_it_working_until_it_finishes_or_stops() {
        use klobuk_core::remind::WaitKind;
        for over_as in [RunState::Succeeded, RunState::Failed] {
            for finishes in [true, false] {
                let fx = fixture();
                let blocker = over(&fx, over_as);
                assert!(!listed(&fx).is_empty(), "{over_as}: it waits for the owner");

                let run = worker(&fx).reply(&fx.issue.id, "go on").unwrap();

                assert_eq!(run.state, RunState::Working, "{over_as}");
                let issue = fx.ctx.store.get_issue(&fx.issue.id).unwrap().unwrap();
                assert_eq!(issue.status, Status::InProgress, "{over_as}");
                assert!(comment_by_id(&fx, blocker.id).resolved_at.is_some(), "{over_as}");
                agent_is(&fx, "working");
                tick_watch(&fx);
                assert_eq!(now_run(&fx).state, RunState::Working, "{over_as}");
                assert_eq!(listed(&fx), [], "{over_as}: it works");

                if finishes {
                    // what `klobuk issue finish` writes
                    fx.ctx
                        .store
                        .set_status(&fx.issue.id, Status::InReview, LANE_ORCHESTRATOR)
                        .unwrap();
                    let patch = RunPatch {
                        state: Some(RunState::Finishing),
                        ..RunPatch::default()
                    };
                    fx.ctx.store.update_run(&fx.run.id, &patch).unwrap();
                    assert_eq!(listed(&fx), [], "{over_as}: it is verified");
                } else {
                    agent_is(&fx, "idle");
                    tick_watch(&fx);
                    let run = now_run(&fx);
                    assert_eq!(run.state, RunState::Stalled, "{over_as}");
                    assert_eq!(
                        run.exit_reason.as_deref(),
                        Some("the worker ended its turn without finishing"),
                        "{over_as}"
                    );
                    assert!(
                        listed(&fx).contains(&WaitKind::RunStalled),
                        "{over_as}: {:?}",
                        listed(&fx)
                    );
                    // it goes on by itself, and `a` reaches it
                    agent_is(&fx, "working");
                    tick_watch(&fx);
                    assert_eq!(now_run(&fx).state, RunState::Working, "{over_as}");
                    assert_eq!(listed(&fx), [], "{over_as}");
                    agent_is(&fx, "idle");
                    tick_watch(&fx);
                    let run = worker(&fx).reply(&fx.issue.id, "finish it").unwrap();
                    assert_eq!(run.state, RunState::Working, "{over_as}");
                }
            }
        }
    }

    #[test]
    fn a_reply_is_refused_while_the_branch_is_in_the_merge_queue() {
        for state in [
            MergeState::Queued,
            MergeState::Rebasing,
            MergeState::Gating,
            MergeState::Reviewing,
            MergeState::PrOpen,
            MergeState::Merging,
        ] {
            let fx = fixture();
            over(&fx, RunState::Succeeded);
            let item = fx.ctx.store.merge_queue().unwrap().remove(0);
            move_item(&fx, item.id, state);

            let e = worker(&fx).reply(&fx.issue.id, "go on").unwrap_err();

            assert_eq!(e.code, ErrorCode::Conflict, "{state}");
            assert!(
                e.message.contains("klobuk merge skip asf-1"),
                "{state}: {}",
                e.message
            );
            assert!(!typed(&fx, "go on"), "{state}: nothing is typed");
            assert_eq!(now_run(&fx).state, RunState::Succeeded, "{state}");

            // the way out the message names
            move_item(&fx, item.id, MergeState::Skipped);
            let run = worker(&fx).reply(&fx.issue.id, "go on").unwrap();
            assert_eq!(run.state, RunState::Working, "{state}");
        }
    }

    #[test]
    fn a_worker_that_has_not_ended_a_turn_is_not_stalled_by_its_idle_pane() {
        let fx = fixture();
        parked(&fx, "idle");
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Working);
    }

    // ---- a worker that ends its turn without finishing ----

    /// What the Stop hook records when a turn ends; `waits` when work of the session is still to come.
    pub(super) fn turn_ended(fx: &Fx, waits: bool) {
        signal(fx, RUN_STOP, json!({ WAITS_FOR_OWN_WORK: waits }));
    }

    #[test]
    fn a_first_attempt_worker_that_ended_its_turn_is_stalled_and_listed() {
        use klobuk_core::remind::WaitKind;
        let fx = fixture();
        parked(&fx, "idle");
        turn_ended(&fx, false);

        let seen = tick_watch(&fx);

        let run = now_run(&fx);
        assert_eq!(run.state, RunState::Stalled);
        assert_eq!(
            run.exit_reason.as_deref(),
            Some("the worker ended its turn without finishing")
        );
        assert_eq!(seen.transitions[0].to, RunState::Stalled);
        assert_eq!(listed(&fx), [WaitKind::RunStalled]);
        let issue = fx.ctx.store.get_issue(&fx.issue.id).unwrap().unwrap();
        assert_eq!(issue.status, Status::InProgress, "nothing is closed");

        // said once; it goes on by itself; and `a` reaches it
        agent_is(&fx, "idle");
        assert!(tick_watch(&fx).transitions.is_empty());
        agent_is(&fx, "working");
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Working);
        assert_eq!(listed(&fx), []);
        agent_is(&fx, "idle");
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Stalled);
        let run = worker(&fx).reply(&fx.issue.id, "finish it").unwrap();
        assert_eq!(run.state, RunState::Working);
    }

    #[test]
    fn a_worker_that_waits_for_its_own_work_stalls_only_after_a_turn_that_waits_for_nothing() {
        for sent_back in [false, true] {
            let fx = fixture();
            if sent_back {
                over(&fx, RunState::Succeeded);
                worker(&fx).reply(&fx.issue.id, "go on").unwrap();
                agent_is(&fx, "idle");
            } else {
                parked(&fx, "idle");
            }
            turn_ended(&fx, true);
            tick_watch(&fx);
            assert_eq!(now_run(&fx).state, RunState::Working, "sent back: {sent_back}");
            assert_eq!(listed(&fx), [], "sent back: {sent_back}");

            turn_ended(&fx, false);
            agent_is(&fx, "idle");
            tick_watch(&fx);
            assert_eq!(now_run(&fx).state, RunState::Stalled, "sent back: {sent_back}");
        }
    }

    #[test]
    fn a_worker_that_waits_for_the_api_the_usage_limit_or_an_answer_is_not_stalled() {
        for line in [
            "API Error: Request timed out.",
            "You've hit your session limit · resets 3:45pm",
        ] {
            let fx = fixture();
            parked(&fx, "idle");
            turn_ended(&fx, false);
            shows(&fx, "idle", &pane_after(line, ""));
            tick_watch(&fx);
            assert_eq!(now_run(&fx).state, RunState::Working, "{line}");
        }
        let mut fx = fixture();
        parked(&fx, "idle");
        turn_ended(&fx, false);
        let asked = say(&fx, "agent:asf-1", CommentType::Question, "Which drink?");
        owner_answers(&fx, asked.id);
        pause(&mut fx);
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Working, "the answer is on its way");
    }

    #[test]
    fn a_reviewer_that_ended_its_turn_is_not_stalled() {
        let fx = fixture();
        parked(&fx, "idle");
        turn_ended(&fx, false);
        let review = fx
            .ctx
            .store
            .create_issue(&NewIssue {
                title: "review".into(),
                kind: IssueType::Review,
                status: Status::Ready,
                ..NewIssue::default()
            })
            .unwrap();
        let review = fx
            .ctx
            .store
            .set_status(&review.id, Status::InProgress, LANE_ORCHESTRATOR)
            .unwrap();
        let w = worker(&fx);
        let run = now_run(&fx);
        let handle = Worker::handle(&run).unwrap();
        assert!(w.stall_if_left(&run, &review, &handle).unwrap().is_none());
        assert_eq!(now_run(&fx).state, RunState::Working);
    }

    #[test]
    fn a_reopened_worker_that_asked_waits_with_its_question_not_stalled() {
        let fx = fixture();
        over(&fx, RunState::Succeeded);
        worker(&fx).reply(&fx.issue.id, "go on").unwrap();
        say(&fx, "agent:asf-1", CommentType::Question, "Which drink?");
        agent_is(&fx, "idle");
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Blocked);
    }

    // ---- what nobody in this run asked comes back when the worker stops ----

    pub(super) fn pause(fx: &mut Fx) {
        pause_at(fx, klobuk_core::limits::WindowKind::FiveHour);
    }

    fn pause_at(fx: &mut Fx, kind: klobuk_core::limits::WindowKind) {
        use klobuk_core::limits::{Reading, Source, Window};
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let path = fx.ctx.root.join("limits.json");
        let mut used_up = Reading::default();
        let window = Window {
            used_percentage: 100.0,
            resets_at: now + 3600,
            observed_at: now,
            source: Source::Session,
        };
        used_up.set(kind, window);
        crate::ctx::record_limits(&path, used_up).unwrap();
        fx.ctx.limits_file = Some(crate::ctx::LimitsFile { path, probe: None });
    }

    fn owner_answers(fx: &Fx, asked: i64) {
        fx.ctx
            .store
            .add_comment(&NewComment {
                issue_id: fx.issue.id.clone(),
                author: LANE_HUMAN.into(),
                kind: CommentType::Answer,
                to_lane: fx.issue.id.to_string(),
                body: "tea".into(),
                reply_to: Some(asked),
            })
            .unwrap();
    }

    #[test]
    fn what_another_author_asked_is_listed_once_the_worker_stops() {
        use klobuk_core::remind::WaitKind;
        for (author, kind) in [
            (LANE_ORCHESTRATOR, CommentType::Question),
            ("agent:asf-9", CommentType::Question),
            (LANE_ORCHESTRATOR, CommentType::Blocker),
        ] {
            let fx = fixture();
            parked(&fx, "working");
            say(&fx, author, kind, "Which drink?");
            tick_watch(&fx);
            assert_eq!(listed(&fx), [], "{author} {kind}: the worker is in its turn");
            agent_is(&fx, "idle");
            tick_watch(&fx);
            // one row for the issue: the run, which says what it waits on
            assert!(
                listed(&fx).contains(&WaitKind::RunBlocked),
                "{author} {kind}: {:?}",
                listed(&fx)
            );
            let run = now_run(&fx);
            assert_eq!(
                run.exit_reason.as_deref(),
                Some("Which drink?"),
                "{author} {kind}"
            );
        }
    }

    #[test]
    fn a_question_of_an_earlier_attempt_is_listed_once_the_new_worker_stops() {
        use klobuk_core::remind::WaitKind;
        let mut fx = fixture();
        let asked = say(&fx, "agent:asf-1", CommentType::Question, "Which drink?");
        // times have second precision: the next attempt starts after the question
        std::thread::sleep(Duration::from_millis(1100));
        let patch = RunPatch {
            state: Some(RunState::Failed),
            ..RunPatch::default()
        };
        fx.ctx.store.update_run(&fx.run.id, &patch).unwrap();
        fx.run = fx
            .ctx
            .store
            .create_run(&NewRun {
                issue_id: fx.issue.id.clone(),
                runtime: "fake".into(),
                worktree: ".worktrees/asf-1".into(),
                branch: "feat/asf-1".into(),
                base_sha: fx.run.base_sha.clone(),
                budget_usd: Some(5.0),
            })
            .unwrap();
        parked(&fx, "idle");
        tick_watch(&fx);
        assert_eq!(listed(&fx), [WaitKind::RunBlocked]);
        // and the answer reaches the session
        owner_answers(&fx, asked.id);
        agent_is(&fx, "idle");
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Working);
    }

    #[test]
    fn a_failed_merge_is_listed_again_once_the_reopened_worker_stops() {
        use klobuk_core::remind::WaitKind;
        let fx = fixture();
        over(&fx, RunState::Succeeded);
        worker(&fx).reply(&fx.issue.id, "go on").unwrap();
        assert_eq!(listed(&fx), []);
        agent_is(&fx, "idle");
        tick_watch(&fx);
        // the run speaks for the failed item: one row for the issue
        assert_eq!(listed(&fx), [WaitKind::RunStalled]);
    }

    #[test]
    fn a_reply_to_an_idle_worker_answers_what_another_author_asked() {
        let fx = fixture();
        parked(&fx, "idle");
        let asked = say(&fx, LANE_ORCHESTRATOR, CommentType::Question, "Which drink?");
        worker(&fx).reply(&fx.issue.id, "tea").unwrap();
        assert_eq!(answers_to(&fx, asked.id), 1);
    }

    #[test]
    fn an_answer_held_by_a_pause_neither_stalls_the_worker_nor_is_listed() {
        for state in [RunState::Working, RunState::Stalled] {
            let mut fx = fixture();
            over(&fx, RunState::Succeeded);
            worker(&fx).reply(&fx.issue.id, "go on").unwrap();
            let asked = say(&fx, "agent:asf-1", CommentType::Question, "Which drink?");
            owner_answers(&fx, asked.id);
            let patch = RunPatch {
                state: Some(state),
                ..RunPatch::default()
            };
            fx.ctx.store.update_run(&fx.run.id, &patch).unwrap();
            pause(&mut fx);
            agent_is(&fx, "idle");
            tick_watch(&fx);
            assert_eq!(now_run(&fx).state, state);
            assert_eq!(listed(&fx), [], "{state}: the loop sends it after the pause");

            fx.ctx.limits_file = None;
            agent_is(&fx, "idle");
            tick_watch(&fx);
            assert_eq!(now_run(&fx).state, RunState::Working, "{state}");
        }
    }

    /// The owner answered during the turn, and the pause holds the answer back once the turn has ended:
    /// nothing works until the loop sends it.
    #[test]
    fn a_run_whose_answer_a_long_pause_holds_back_is_no_agent_at_work() {
        use crate::commands::serve::agents_at_work;
        use klobuk_core::limits::WindowKind;
        for held in [false, true] {
            let mut fx = fixture();
            let asked = if held {
                parked(&fx, "working");
                let asked = say(&fx, "agent:asf-1", CommentType::Question, "Which drink?");
                let question = json!({ "id": asked.id, "text": asked.body });
                signal(
                    &fx,
                    DIALOG_ASKED,
                    json!({ "mode": HELD, "questions": [question] }),
                );
                asked
            } else {
                over(&fx, RunState::Succeeded);
                worker(&fx).reply(&fx.issue.id, "go on").unwrap();
                say(&fx, "agent:asf-1", CommentType::Question, "Which drink?")
            };
            owner_answers(&fx, asked.id);
            let patch = RunPatch {
                state: Some(RunState::Working),
                ..RunPatch::default()
            };
            fx.ctx.store.update_run(&fx.run.id, &patch).unwrap();
            pause_at(&mut fx, WindowKind::Weekly);

            agent_is(&fx, "working");
            tick_watch(&fx);
            assert_eq!(
                agents_at_work(&fx.ctx).unwrap(),
                1,
                "held {held}: still in its turn"
            );

            agent_is(&fx, "idle");
            tick_watch(&fx);
            tick_watch(&fx);
            assert_eq!(now_run(&fx).state, RunState::Working, "held {held}");
            assert_eq!(agents_at_work(&fx.ctx).unwrap(), 0, "held {held}");

            fx.ctx.limits_file = None;
            tick_watch(&fx);
            assert!(
                !waits_to_be_sent(&fx.ctx, &now_run(&fx)).unwrap(),
                "held {held}: sent"
            );
        }
    }

    #[test]
    fn the_blocker_of_an_unsent_answer_stays_open_when_the_session_goes_on() {
        let mut fx = fixture();
        parked(&fx, "idle");
        let asked = say(&fx, "agent:asf-1", CommentType::Question, "Which drink?");
        tick_watch(&fx);
        fx.ctx.config.worker.prompt_timeout_ms = 200;
        owner_answers(&fx, asked.id);
        FakeRuntime::new(fake_path(&fx))
            .script(
                json!({ "info": [{ "state": "idle" }], "prompt": [{ "unsent": true, "swallow_enter": 99 }] }),
            )
            .unwrap();
        tick_watch(&fx);
        let failed = |fx: &Fx| {
            let all = fx.ctx.store.comments(&fx.issue.id).unwrap();
            all.into_iter()
                .find(|c| c.kind == CommentType::Blocker && c.body.contains("could not be sent"))
                .expect("the send failed")
        };
        let blocker = failed(&fx);
        agent_is(&fx, "working");
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Working);
        assert_eq!(comment_by_id(&fx, blocker.id).resolved_at, None);
    }

    #[test]
    fn a_failed_run_whose_worker_finished_again_waits_for_the_gate_slot_not_for_the_owner() {
        use klobuk_core::remind::WaitKind;
        let fx = fixture();
        run_in(&fx, RunState::Failed);
        let patch = RunPatch {
            finished_at: Some("2026-01-02T03:04:05Z".into()),
            ..RunPatch::default()
        };
        fx.ctx.store.update_run(&fx.run.id, &patch).unwrap();
        fx.ctx
            .store
            .set_status(&fx.issue.id, Status::Blocked, LANE_ORCHESTRATOR)
            .unwrap();
        say(
            &fx,
            LANE_ORCHESTRATOR,
            CommentType::Blocker,
            "Verification failed",
        );
        assert!(listed(&fx).contains(&WaitKind::RunFailed), "{:?}", listed(&fx));
        // what `klobuk issue finish` writes for a run that is over
        fx.ctx
            .store
            .set_status(&fx.issue.id, Status::InReview, LANE_ORCHESTRATOR)
            .unwrap();
        say(&fx, "agent:asf-1", CommentType::Status, "finished");
        assert_eq!(listed(&fx), []);
        let none = Default::default();
        let snap = crate::tui::snapshot::load_snapshot(&fx.ctx, None, &none, &Default::default()).unwrap();
        assert!(snap.needs_you.is_empty(), "{:?}", snap.needs_you);
    }

    // ---- a dialog with several questions (asf-124) ------------------------------------------------
    // The three screens below are captures of Claude Code 2.1.325 (AskUserQuestion, two questions).

    pub(super) const TABS_FIRST: &str = "←  ☐ First  ☐ Second  ✔ Submit  →\nPick A or B?\n❯ 1. A\n     Wybór A\n  2. B\n     Wybór B\n  3. Type something.\n──────────\n  4. Chat about this\nEnter to select · Tab/Arrow keys to navigate · Esc to cancel";
    pub(super) const TABS_SECOND: &str = "←  ☒ First  ☐ Second  ✔ Submit  →\nPick X or Y?\n❯ 1. X\n     Wybór X\n  2. Y\n     Wybór Y\n  3. Type something.\n──────────\n  4. Chat about this\nEnter to select · Tab/Arrow keys to navigate · Esc to cancel";
    pub(super) const TABS_REVIEW: &str = "←  ☒ First  ☒ Second  ✔ Submit  →\nReview your answers\n ● Pick A or B?\n   → A\n ● Pick X or Y?\n   → Y\nReady to submit your answers?\n❯ 1. Submit answers\n  2. Cancel";

    // ---- a worker that stopped and waits for the owner -------------------------------------------

    /// A working run of an in-progress issue whose pane reports `agent`.
    pub(super) fn parked(fx: &Fx, agent: &str) -> Run {
        let run = run_in(fx, RunState::Working);
        fx.ctx
            .store
            .set_status(&fx.issue.id, Status::InProgress, LANE_ORCHESTRATOR)
            .unwrap();
        FakeRuntime::new(fake_path(fx))
            .script(json!({ "info": [{ "state": agent }] }))
            .unwrap();
        run
    }

    pub(super) fn blocker_by_worker(fx: &Fx) -> Comment {
        say(
            fx,
            "agent:asf-1",
            CommentType::Blocker,
            "ffmpeg is missing\ncheck: ffmpeg -version",
        )
    }

    pub(super) fn tick_watch(fx: &Fx) -> WatchResult {
        worker(fx).watch_in(GateMode::Background).unwrap()
    }

    pub(super) fn now_run(fx: &Fx) -> Run {
        fx.ctx.store.get_run(&fx.run.id).unwrap().unwrap()
    }

    pub(super) fn answers_to(fx: &Fx, id: i64) -> usize {
        let list = fx.ctx.store.comments(&fx.issue.id).unwrap();
        list.iter()
            .filter(|c| c.reply_to == Some(id) && c.kind == CommentType::Answer)
            .count()
    }

    #[test]
    fn a_missing_pane_fails_the_run_and_frees_the_issue() {
        let fx = fixture();
        let claim = NewClaim {
            worker: "asf-1".into(),
            run_id: None,
            worktree: None,
            branch: None,
            note: None,
        };
        fx.ctx.store.claim(&fx.issue.id, &claim).unwrap();
        parked(&fx, "idle");
        fx.ctx
            .store
            .update_run(
                &fx.run.id,
                &RunPatch {
                    agent_name: Some("gone".into()),
                    ..RunPatch::default()
                },
            )
            .unwrap();
        tick_watch(&fx);
        let run = now_run(&fx);
        assert_eq!(run.state, RunState::Failed);
        assert!(run.exit_reason.unwrap().contains("pane is gone"));
        let issue = fx.ctx.store.get_issue(&fx.issue.id).unwrap().unwrap();
        assert_eq!(issue.status, Status::Ready, "the issue can start again");
    }

    #[test]
    fn a_message_to_a_missing_pane_is_reported_as_not_delivered() {
        let fx = fixture();
        parked(&fx, "idle");
        fx.ctx
            .store
            .update_run(
                &fx.run.id,
                &RunPatch {
                    agent_name: Some("gone".into()),
                    ..RunPatch::default()
                },
            )
            .unwrap();
        let e = worker(&fx).reply(&fx.issue.id, "hello").unwrap_err();
        assert!(e.message.contains("not delivered"), "{}", e.message);
    }

    #[test]
    fn a_session_that_stops_reporting_is_failed_after_a_second_look() {
        let fx = fixture();
        parked(&fx, "idle");
        let run = now_run(&fx);
        let dir = fx.ctx.root.join(FACTORY_DIR).join(RUNS_DIR).join("asf-1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("alive"), format!("{}\n2020-01-01T00:00:00Z", run.id)).unwrap();
        tick_watch(&fx);
        assert_eq!(
            now_run(&fx).state,
            RunState::Working,
            "one look is not enough (the machine may have slept)"
        );
        std::fs::write(dir.join("silent"), format!("{}\n2020-01-01T00:00:00Z", run.id)).unwrap();
        FakeRuntime::new(fake_path(&fx))
            .script(json!({ "info": [{ "state": "idle" }] }))
            .unwrap();
        tick_watch(&fx);
        let run = now_run(&fx);
        assert_eq!(run.state, RunState::Failed);
        assert!(run.exit_reason.unwrap().contains("factory settings"));
    }

    #[test]
    fn a_session_that_never_reported_is_not_judged_silent() {
        let fx = fixture();
        parked(&fx, "idle");
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Working);
    }
    #[test]
    fn klobuk_leaves_the_answer_of_a_recorded_dialog_to_the_hook() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        let asked = say(&fx, "agent:asf-1", CommentType::Question, "Pick one?");
        fx.ctx
            .store
            .append_event(&NewEvent {
                kind: DIALOG_ASKED.into(),
                issue_id: Some(fx.issue.id.clone()),
                run_id: Some(fx.run.id.clone()),
                actor: None,
                payload: json!({ "tool_use_id": "t", "questions": [{ "id": asked.id, "text": "Pick one?" }] }),
            })
            .unwrap();
        worker(&fx).reply(&fx.issue.id, "the first").unwrap();
        assert_eq!(answers_to(&fx, asked.id), 0, "the hook records it, exactly once");
    }

    pub(super) fn prompts(fx: &Fx) -> Vec<String> {
        let log = FakeRuntime::new(fake_path(fx)).log();
        log.iter()
            .filter(|e| e.op == "prompt")
            .map(|e| e.args["text"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    #[test]
    fn a_reply_to_a_stopped_scope_question_answers_it_and_keeps_the_scope() {
        let fx = fixture();
        parked(&fx, "idle");
        let asked = say(
            &fx,
            "agent:asf-1",
            CommentType::Question,
            "SCOPE: docs/a.md because x",
        );
        tick_watch(&fx);
        worker(&fx).reply(&fx.issue.id, "do without that file").unwrap();
        assert_eq!(answers_to(&fx, asked.id), 1);
        let issue = fx.ctx.store.get_issue(&fx.issue.id).unwrap().unwrap();
        assert_eq!(issue.file_scope, ["src/**"]);
    }

    #[test]
    fn a_reply_to_a_waiting_worker_answers_only_what_it_waits_with() {
        let fx = fixture();
        parked(&fx, "idle");
        let older = say(&fx, "agent:asf-1", CommentType::Question, "keep the old name?");
        let blocker = blocker_by_worker(&fx);
        tick_watch(&fx);
        worker(&fx).reply(&fx.issue.id, "installed it").unwrap();
        assert_eq!(answers_to(&fx, blocker.id), 1);
        assert_eq!(answers_to(&fx, older.id), 0, "nobody answered it");
    }

    #[test]
    fn a_run_stopped_for_its_budget_is_not_freed_for_a_new_start() {
        let fx = fixture();
        parked(&fx, "idle");
        let lost = RunPatch {
            state: Some(RunState::OverBudget),
            agent_name: Some("gone".into()),
            ..RunPatch::default()
        };
        fx.ctx.store.update_run(&fx.run.id, &lost).unwrap();
        tick_watch(&fx);
        assert_eq!(
            now_run(&fx).state,
            RunState::OverBudget,
            "the owner decides about the money"
        );
    }
    /// A runtime in which the loop takes a whole look between the send of a prompt and what follows it.
    struct TickMidway {
        inner: FakeRuntime,
        root: PathBuf,
        path: PathBuf,
        agent: &'static str,
    }

    impl AgentRuntime for TickMidway {
        fn health(&self) -> Result<RuntimeInfo, RuntimeError> {
            self.inner.health()
        }
        fn open_workspace(&self, r: &OpenWorkspace) -> Result<WorkspaceRef, RuntimeError> {
            self.inner.open_workspace(r)
        }
        fn start_agent(&self, r: &StartAgent) -> Result<AgentInfo, RuntimeError> {
            self.inner.start_agent(r)
        }
        fn prompt(
            &self,
            h: &AgentHandle,
            text: &str,
            until: &[AgentState],
            timeout_ms: u64,
        ) -> Result<AgentInfo, RuntimeError> {
            let sent = self.inner.prompt(h, text, until, timeout_ms);
            FakeRuntime::new(self.path.clone())
                .script(json!({ "info": [{ "state": self.agent }] }))
                .unwrap();
            let db = self.root.join(FACTORY_DIR).join("factory.db");
            let ctx = Ctx {
                root: self.root.clone(),
                config: Config::default(),
                store: SqliteStore::open(&db).unwrap(),
                lane: LANE_ORCHESTRATOR.into(),
                limits_file: None,
            };
            let tick = Worker {
                ctx: &ctx,
                rt: Box::new(FakeRuntime::new(self.path.clone())),
                vcs: GitCli,
            };
            tick.watch_in(GateMode::Background).unwrap();
            sent
        }
        fn wait(
            &self,
            h: &AgentHandle,
            until: &[AgentState],
            timeout_ms: u64,
        ) -> Result<AgentInfo, RuntimeError> {
            self.inner.wait(h, until, timeout_ms)
        }
        fn info(&self, h: &AgentHandle) -> Result<AgentInfo, RuntimeError> {
            self.inner.info(h)
        }
        fn read(&self, h: &AgentHandle, lines: u32) -> Result<String, RuntimeError> {
            self.inner.read(h, lines)
        }
        fn send_keys(&self, h: &AgentHandle, keys: &[&str]) -> Result<(), RuntimeError> {
            self.inner.send_keys(h, keys)
        }
        fn focus(&self, h: &AgentHandle) -> Result<(), RuntimeError> {
            self.inner.focus(h)
        }
        fn report(
            &self,
            pane_id: &str,
            title: Option<&str>,
            tokens: &[(String, String)],
        ) -> Result<(), RuntimeError> {
            self.inner.report(pane_id, title, tokens)
        }
        fn close_workspace(&self, workspace_id: &str) -> Result<(), RuntimeError> {
            self.inner.close_workspace(workspace_id)
        }
        fn notify(&self, title: &str, body: &str, sound: Option<&str>) -> Result<(), RuntimeError> {
            self.inner.notify(title, body, sound)
        }
    }

    fn reply_with_a_look_midway(fx: &Fx, agent: &'static str) -> Run {
        let w = Worker {
            ctx: &fx.ctx,
            rt: Box::new(TickMidway {
                inner: FakeRuntime::new(fake_path(fx)),
                root: fx.ctx.root.clone(),
                path: fake_path(fx),
                agent,
            }),
            vcs: GitCli,
        };
        w.reply(&fx.issue.id, "installed it").unwrap()
    }

    #[test]
    fn a_reply_answers_the_waiting_comment_when_the_loop_looks_in_between() {
        let fx = fixture();
        parked(&fx, "idle");
        let older = say(&fx, "agent:asf-1", CommentType::Question, "keep the old name?");
        let blocker = blocker_by_worker(&fx);
        tick_watch(&fx);
        assert_eq!(reply_with_a_look_midway(&fx, "working").state, RunState::Working);
        assert_eq!(answers_to(&fx, blocker.id), 1);
        assert_eq!(answers_to(&fx, older.id), 0);
    }

    #[test]
    fn a_reply_before_the_first_look_answers_the_comment_the_worker_stopped_with() {
        for midway in [None, Some("idle")] {
            let fx = fixture();
            parked(&fx, "idle");
            let asked = blocker_by_worker(&fx);
            let run = match midway {
                None => worker(&fx).reply(&fx.issue.id, "installed it").unwrap(),
                Some(state) => reply_with_a_look_midway(&fx, state),
            };
            assert_eq!(run.state, RunState::Working, "{midway:?}");
            assert_eq!(answers_to(&fx, asked.id), 1, "{midway:?}");
        }
    }
    #[test]
    fn a_dismissed_two_question_dialog_is_closed_for_both_questions() {
        let fx = fixture();
        parked(&fx, "idle");
        let older = say(&fx, "agent:asf-1", CommentType::Question, "Which drink?");
        let newer = say(&fx, "agent:asf-1", CommentType::Question, "Which size?");
        let questions =
            json!([{ "id": older.id, "text": "Which drink?" }, { "id": newer.id, "text": "Which size?" }]);
        fx.ctx
            .store
            .append_event(&NewEvent {
                kind: DIALOG_ASKED.into(),
                issue_id: Some(fx.issue.id.clone()),
                run_id: Some(fx.run.id.clone()),
                actor: None,
                payload: json!({ "tool_use_id": "t", "questions": questions }),
            })
            .unwrap();
        let shown = || {
            let none = Default::default();
            crate::tui::snapshot::load_snapshot(&fx.ctx, None, &none, &Default::default()).unwrap()
        };
        tick_watch(&fx);
        let closed: Vec<i64> = shown().closed_dialogs.into_iter().collect();
        assert_eq!(closed, [older.id, newer.id]);
        worker(&fx).reply(&fx.issue.id, "large").unwrap();
        assert_eq!(answers_to(&fx, newer.id), 1);
        let rows = shown().needs_you;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(
            rows[0]
                .text
                .starts_with("dialog closed without a choice: Which drink?"),
            "{rows:?}"
        );
    }
    pub(super) fn asked_dialog(fx: &Fx, call: &str, question: &Comment) {
        fx.ctx
            .store
            .append_event(&NewEvent {
                kind: DIALOG_ASKED.into(),
                issue_id: Some(fx.issue.id.clone()),
                run_id: Some(fx.run.id.clone()),
                actor: None,
                payload: json!({ "tool_use_id": call, "questions": [{ "id": question.id, "text": question.body }] }),
            })
            .unwrap();
    }

    // ---- a question dialog that is still open (asf-314) --------------------------------------------

    // The layout Claude Code 2.1.354 draws (sample content).
    pub(super) const NEW_ONE: &str = "────────\n  Ask · Colour\n  │ Which colour should the header use?\n  ❯ 1. Blue\n       (Recommended) Matches the logo.\n    2. Green\n       Matches the footer.\n    3. Type something else\n  ↑/↓ to navigate · enter to select · esc to cancel\n────────";
    pub(super) const NEW_TABS: &str = "────────\n  Ask  Colour   Font   Size   Submit\n  │ Which colour should the header use?\n  ❯ 1. Blue\n       (Recommended) Matches the logo.\n    2. Green\n       Matches the footer.\n    3. Type something else\n  ↑/↓ to navigate · ←/→ to switch · enter to select · esc to cancel\n────────";
    const PROMPT_BOX: &str = "● User declined to answer questions\n────────\n❯ \n────────\n  ? for shortcuts";

    /// A working run whose hook recorded an open dialog and whose runtime reports `state` over `screen`.
    pub(super) fn asking(fx: &Fx, state: &str, screen: &str) -> Comment {
        parked(fx, "idle");
        let q = say(fx, "agent:asf-1", CommentType::Question, "Which colour?");
        asked_dialog(fx, "t", &q);
        shows(fx, state, screen);
        q
    }

    pub(super) fn shows(fx: &Fx, state: &str, screen: &str) {
        FakeRuntime::new(fake_path(fx))
            .script(json!({ "info": [{ "state": state }], "screen": screen }))
            .unwrap();
    }

    fn signal(fx: &Fx, kind: &str, payload: serde_json::Value) {
        fx.ctx
            .store
            .append_event(&NewEvent {
                kind: kind.into(),
                issue_id: Some(fx.issue.id.clone()),
                run_id: Some(fx.run.id.clone()),
                actor: Some("hook".into()),
                payload,
            })
            .unwrap();
    }

    fn closed_events(fx: &Fx) -> usize {
        events_in(&fx.ctx.store, &fx.issue.id, &[DIALOG_CLOSED])
            .unwrap()
            .len()
    }

    fn long_silent(fx: &Fx) {
        let dir = silent_dir(fx);
        for name in ["alive", "silent"] {
            std::fs::write(dir.join(name), format!("{}\n2020-01-01T00:00:00Z", fx.run.id)).unwrap();
        }
    }

    #[test]
    fn an_open_dialog_the_runtime_calls_idle_waits_for_the_answer() {
        for screen in [NEW_ONE, NEW_TABS, TABS_FIRST] {
            for state in ["idle", "done"] {
                let fx = fixture();
                asking(&fx, state, screen);
                for _ in 0..2 {
                    tick_watch(&fx);
                    let run = now_run(&fx);
                    assert_eq!(run.state, RunState::Blocked, "{state}: {screen}");
                    assert_eq!(run.exit_reason, None, "{state}: {screen}");
                }
                assert_eq!(closed_events(&fx), 0, "{state}: {screen}");
            }
        }
    }

    #[test]
    fn an_open_dialog_past_the_silence_limits_keeps_its_session() {
        let fx = fixture();
        asking(&fx, "idle", NEW_ONE);
        long_silent(&fx);
        for _ in 0..2 {
            tick_watch(&fx);
            assert_eq!(now_run(&fx).state, RunState::Blocked);
        }
    }

    #[test]
    fn a_dialog_the_pane_no_longer_shows_was_closed_without_a_choice() {
        // no signal came: a Claude Code without the Interrupt hook
        let fx = fixture();
        asking(&fx, "idle", PROMPT_BOX);
        tick_watch(&fx);
        let reason = now_run(&fx).exit_reason.unwrap();
        assert!(reason.starts_with("dialog closed without a choice"), "{reason}");
        assert_eq!(closed_events(&fx), 1);
    }

    #[test]
    fn a_restored_session_with_a_recorded_dialog_is_still_given_up_on() {
        let fx = fixture();
        asking(&fx, "idle", PROMPT_BOX);
        long_silent(&fx);
        tick_watch(&fx);
        let run = now_run(&fx);
        assert_eq!(run.state, RunState::Failed);
        assert!(run.exit_reason.unwrap().contains("factory settings"));
    }

    #[test]
    fn a_signal_that_the_dialog_ended_wins_over_the_pane_and_the_runtime() {
        let interrupted = |q: i64| (DIALOG_CLOSED, json!({ "ids": [q], "interrupted": true }));
        let stopped = |_: i64| ("run.stop", json!({}));
        for end in [&interrupted as &dyn Fn(i64) -> _, &stopped] {
            let fx = fixture();
            let q = asking(&fx, "blocked", NEW_ONE);
            let (kind, payload) = end(q.id);
            signal(&fx, kind, payload);
            if kind == "run.stop" {
                // a stale screen only: the runtime agrees that the turn is over
                shows(&fx, "idle", NEW_ONE);
            }
            tick_watch(&fx);
            let reason = now_run(&fx).exit_reason.unwrap();
            assert!(
                reason.starts_with("dialog closed without a choice"),
                "{kind}: {reason}"
            );
        }
    }

    #[test]
    fn a_returned_dialog_is_not_open_even_over_a_stale_screen() {
        let fx = fixture();
        asking(&fx, "idle", NEW_ONE);
        signal(&fx, DIALOG_RETURNED, json!({ "tool_use_id": "t" }));
        tick_watch(&fx);
        assert_ne!(now_run(&fx).exit_reason, None);
    }

    #[test]
    fn nothing_is_typed_as_a_prompt_into_an_open_dialog() {
        for screen in [NEW_ONE, NEW_TABS] {
            let fx = fixture();
            asking(&fx, "idle", screen);
            tick_watch(&fx);
            let e = worker(&fx).reply(&fx.issue.id, "blue").unwrap_err();
            assert!(e.message.contains("dialog"), "{}", e.message);
            assert!(prompts(&fx).is_empty(), "{:?}", prompts(&fx));
        }
    }

    pub(super) fn shows_in_a_short_pane(fx: &Fx, state: &str, screen: &str) {
        FakeRuntime::new(fake_path(fx))
            .script(json!({ "info": [{ "state": state }], "screen": screen, "rows": 20 }))
            .unwrap();
    }

    #[test]
    fn the_blocker_of_a_short_pane_shows_the_dialog() {
        let fx = fixture();
        asking(&fx, "idle", NEW_ONE);
        shows_in_a_short_pane(&fx, "working", NEW_ONE);
        tick_watch(&fx);
        let comments = fx.ctx.store.comments(&fx.issue.id).unwrap();
        let blocker = comments.iter().find(|c| c.kind == CommentType::Blocker);
        assert!(
            blocker.is_some_and(|c| c.body.contains("Which colour")),
            "{blocker:?}"
        );
    }

    #[test]
    fn a_refused_pane_read_does_not_block_a_working_agent() {
        // Herdr refuses 40 lines of a working agent in a shorter pane
        let fx = fixture();
        asking(&fx, "idle", NEW_ONE);
        shows_in_a_short_pane(&fx, "working", "● Bash(cargo test)");
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Working);
    }

    #[test]
    fn a_dialog_in_a_short_pane_of_a_working_agent_is_still_seen() {
        let fx = fixture();
        asking(&fx, "idle", NEW_ONE);
        shows_in_a_short_pane(&fx, "working", NEW_ONE);
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Blocked);
        shows_in_a_short_pane(&fx, "working", NEW_ONE);
        let e = worker(&fx).reply(&fx.issue.id, "blue").unwrap_err();
        assert!(e.message.contains("dialog"), "{}", e.message);
        assert!(prompts(&fx).is_empty(), "{:?}", prompts(&fx));
    }

    fn silent_dir(fx: &Fx) -> PathBuf {
        let dir = fx.ctx.root.join(FACTORY_DIR).join(RUNS_DIR).join("asf-1");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seconds_ago(s: i64) -> String {
        (OffsetDateTime::now_utc() - time::Duration::seconds(s))
            .format(&Rfc3339)
            .unwrap()
    }

    #[test]
    fn the_second_look_waits_several_status_line_refreshes() {
        assert!(SILENT_CONFIRM_S >= 3 * STATUS_REFRESH_S as i64);
        let fx = fixture();
        parked(&fx, "idle");
        let dir = silent_dir(&fx);
        std::fs::write(dir.join("alive"), format!("{}\n2020-01-01T00:00:00Z", fx.run.id)).unwrap();
        // a little over one refresh after the first look: a healthy session may only report now
        let first = seconds_ago(STATUS_REFRESH_S as i64 + 30);
        std::fs::write(dir.join("silent"), format!("{}\n{first}", fx.run.id)).unwrap();
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Working);
    }

    #[test]
    fn a_silent_mark_of_an_earlier_run_says_nothing_about_a_new_one() {
        let fx = fixture();
        let run = run_in(&fx, RunState::Working);
        let dir = silent_dir(&fx);
        std::fs::write(
            dir.join("silent"),
            format!("an-earlier-run\n{}", seconds_ago(3_600)),
        )
        .unwrap();
        assert!(!is_marked_silent(&fx.ctx.root, &run));
        std::fs::write(dir.join("silent"), format!("{}\n{}", run.id, seconds_ago(3_600))).unwrap();
        assert!(is_marked_silent(&fx.ctx.root, &run));
        // just marked: the session may simply not have had its turn to report yet
        std::fs::write(dir.join("silent"), format!("{}\n{}", run.id, seconds_ago(5))).unwrap();
        assert!(!is_marked_silent(&fx.ctx.root, &run));
    }

    // ---- a session Herdr reopened after a restart of the computer ----

    pub(super) const SESSION: &str = "11111111-2222-3333-4444-555555555555";

    pub(super) fn fake(fx: &Fx) -> FakeRuntime {
        FakeRuntime::new(fake_path(fx))
    }

    /// A worker started the real way, on its own issue, with some work already counted.
    pub(super) fn started(fx: &Fx) -> Run {
        let issue = fx
            .ctx
            .store
            .create_issue(&NewIssue {
                title: "add farewell".into(),
                status: Status::Ready,
                file_scope: vec!["src/**".into()],
                ..NewIssue::default()
            })
            .unwrap();
        let run = worker(fx).start(&issue.id, None).unwrap().run;
        fx.ctx
            .store
            .update_run(
                &run.id,
                &RunPatch {
                    cost_usd: Some(1.27),
                    tool_calls: Some(39),
                    claude_session_id: Some(SESSION.into()),
                    ..RunPatch::default()
                },
            )
            .unwrap()
    }

    pub(super) fn restart(fx: &Fx, run: &Run) {
        fake(fx).restart_computer(run.issue_id.as_str(), SESSION).unwrap();
    }

    pub(super) fn run_of(fx: &Fx, run: &Run) -> Run {
        fx.ctx.store.get_run(&run.id).unwrap().unwrap()
    }

    pub(super) fn starts(fx: &Fx) -> Vec<Vec<String>> {
        fake(fx)
            .log()
            .iter()
            .filter(|e| e.op == "start_agent")
            .map(|e| serde_json::from_value(e.args["args"].clone()).unwrap())
            .collect()
    }

    pub(super) fn kinds(fx: &Fx, run: &Run) -> Vec<String> {
        events_in(&fx.ctx.store, &run.issue_id, &[REOPENING, REOPENED, GO_ON])
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect()
    }

    /// Another factory's session, and the owner's own resumed one.
    pub(super) const OTHER: &str = "6f1c2b7a-0d4e-4c59-9a1b-3e8f5d2c7a10";
    pub(super) const ELSEWHERE: [&str; 4] = [
        "--settings",
        "/elsewhere/.factory/runs/asf-1/settings.json",
        "--session-id",
        OTHER,
    ];
    pub(super) const OWNERS: [&str; 2] = ["--resume", OTHER];

    pub(super) fn hand_over(fx: &Fx, run: &Run, args: &[&str]) {
        fake(fx).hand_over(run.issue_id.as_str(), args).unwrap();
    }

    pub(super) fn ops(fx: &Fx, op: &str) -> usize {
        fake(fx).log().iter().filter(|e| e.op == op).count()
    }

    pub(super) fn is_open(fx: &Fx, run: &Run) -> bool {
        let ws = run.workspace_id.clone().unwrap();
        fake(fx).open_workspaces().contains(&ws)
    }

    /// What the events say about workspaces that were not closed.
    pub(super) fn still_open(fx: &Fx, run: &Run) -> Vec<(String, serde_json::Value)> {
        events_in(
            &fx.ctx.store,
            &run.issue_id,
            &["workspace.left_open", WORKSPACE_CLOSE_FAILED],
        )
        .unwrap()
        .into_iter()
        .map(|e| (e.kind, e.payload["workspace_id"].clone()))
        .collect()
    }

    pub(super) fn left_open(run: &Run) -> Vec<(String, serde_json::Value)> {
        vec![("workspace.left_open".into(), json!(run.workspace_id))]
    }

    fn status_of(fx: &Fx, run: &Run) -> Status {
        fx.ctx.store.get_issue(&run.issue_id).unwrap().unwrap().status
    }

    #[test]
    fn an_abort_leaves_another_session_under_the_stored_id_alone() {
        for args in [&ELSEWHERE[..], &OWNERS[..]] {
            let fx = fixture();
            let run = started(&fx);
            hand_over(&fx, &run, args);

            let ended = worker(&fx).abort(&run.issue_id).unwrap();

            assert_eq!(ended.state, RunState::Aborted, "{args:?}");
            assert_eq!(status_of(&fx, &run), Status::Ready, "{args:?}");
            assert!(fx.ctx.store.active_claims().unwrap().is_empty(), "{args:?}");
            assert_eq!(ops(&fx, "send_keys"), 0, "{args:?}");
            assert!(is_open(&fx, &run), "{args:?}");
            assert_eq!(still_open(&fx, &run), left_open(&run), "{args:?}");
        }
    }

    #[test]
    fn an_abort_stops_and_closes_the_pane_of_its_own_session() {
        // Herdr may have lost the name: the keys go to the pane that was looked at
        for named in [true, false] {
            let fx = fixture();
            let run = started(&fx);
            if !named {
                fake(&fx).forget_name(run.issue_id.as_str()).unwrap();
            }

            worker(&fx).abort(&run.issue_id).unwrap();

            let keys: Vec<_> = fake(&fx)
                .log()
                .into_iter()
                .filter(|e| e.op == "send_keys")
                .map(|e| e.args["name"].as_str().unwrap().to_string())
                .collect();
            assert_eq!(keys, vec![run.pane_id.clone().unwrap(); 3], "{named}");
            assert!(!is_open(&fx, &run), "{named}");
            assert_eq!(still_open(&fx, &run), [], "{named}");
        }
    }

    #[test]
    fn an_abort_of_a_run_whose_workspace_is_gone_records_nothing() {
        let fx = fixture();
        let run = started(&fx);
        fake(&fx)
            .close_workspace(run.workspace_id.as_deref().unwrap())
            .unwrap();
        worker(&fx).abort(&run.issue_id).unwrap();
        assert_eq!(ops(&fx, "send_keys"), 0);
        assert_eq!(still_open(&fx, &run), []);
    }

    #[test]
    fn an_abort_that_cannot_look_into_the_pane_sends_nothing_and_still_ends_the_run() {
        let fx = fixture();
        let run = started(&fx);
        fake(&fx)
            .script(json!({ "command_lines": [{ "error": "socket closed" }] }))
            .unwrap();
        let ended = worker(&fx).abort(&run.issue_id).unwrap();
        assert_eq!(ended.state, RunState::Aborted);
        assert_eq!((ops(&fx, "send_keys"), ops(&fx, "close_workspace")), (0, 0));
        let failed = vec![(WORKSPACE_CLOSE_FAILED.to_string(), json!(run.workspace_id))];
        assert_eq!(still_open(&fx, &run), failed);
    }

    #[test]
    fn a_lost_run_leaves_another_session_under_the_stored_id_alone() {
        let fx = fixture();
        let run = started(&fx);
        hand_over(&fx, &run, &ELSEWHERE);

        tick_watch(&fx);

        assert_eq!(run_of(&fx, &run).state, RunState::Failed);
        assert_eq!(status_of(&fx, &run), Status::Ready);
        assert_eq!((ops(&fx, "send_keys"), ops(&fx, "close_workspace")), (0, 0));
        assert!(is_open(&fx, &run));
        assert_eq!(still_open(&fx, &run), left_open(&run));
    }

    #[test]
    fn a_lost_run_closes_the_workspace_of_its_own_session() {
        let fx = fixture();
        let run = started(&fx);
        fake(&fx).forget_name(run.issue_id.as_str()).unwrap();
        tick_watch(&fx);
        assert_eq!(run_of(&fx, &run).state, RunState::Failed);
        assert!(!is_open(&fx, &run));
        assert_eq!(still_open(&fx, &run), []);
    }
}
