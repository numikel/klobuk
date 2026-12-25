//! Gates and verification: the gate slot of `klobuk serve`, its live file, and the check of a
//! finished worker before its branch is queued.

use std::collections::VecDeque;
use std::sync::mpsc::{self, TryRecvError};
use std::sync::{Mutex, PoisonError};

use klobuk_core::config::GateWhen;
use klobuk_core::redact::redact_home_paths;
use klobuk_vcs::gates::{infra_stop, run_gates_watched, stage_specs, GateEvent, InfraStop};
use klobuk_vcs::run_gates;
use serde::Deserialize;

use super::*;

/// Where the gates of a verification or of a merge step run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateMode {
    /// In the calling thread: the call returns when the gates are finished (one-shot commands).
    Inline,
    /// On the `GateSlot` of `klobuk serve`: the call starts the gate run and returns at once; a later tick
    /// concludes it. Store writes stay on the tick thread either way.
    Background,
}

/// Event a successful verification appends to its run: the branch `head` the gates ran on and their
/// `gates` results, the skipped ones included. The merge queue reads it to skip gates that already
/// passed on that very commit (`[merge] reuse_verification`); the newest one of a run counts.
pub const RUN_VERIFIED: &str = "run.verified";

/// A gate failure that says nothing about the code (see [`InfraStop`]): the runner stopped it, the
/// linker could not open a file (which `run_gates` already reran) or it has no exit code. Such a gate
/// is not sent to the worker, which could not fix it.
pub fn is_environmental(r: &GateResult) -> bool {
    infra_stop(r).is_some()
}

/// The longest reason kept: it can quote a line of the gate output.
const STOP_REASON_CHARS: usize = 300;

/// `text` with every path under a home directory starting with `~`, as stored text has it.
fn without_home(text: &str) -> String {
    let homes: Vec<String> = ["USERPROFILE", "HOME"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|h| h.to_string_lossy().into_owned())
        .collect();
    let homes: Vec<&str> = homes.iter().map(String::as_str).collect();
    redact_home_paths(text, &homes).into_owned()
}

/// Why `r` counts as stopped by the infrastructure, in plain words; `None` when it does not.
pub fn stop_reason(r: &GateResult) -> Option<String> {
    let why = without_home(&infra_stop(r)?.to_string());
    Some(why.chars().take(STOP_REASON_CHARS).collect())
}

/// What a rerun event records about the stopped gate `r` that ran on `head`: `gate`, `head`, the
/// `reason` (`timeout` with its `limit_s`, `slow_tests`, `linker_lock`, `no_exit_code`), the same in
/// plain words (`why`) and the `tail` of the output.
pub fn rerun_payload(r: &GateResult, head: &str) -> serde_json::Value {
    let stop = infra_stop(r);
    let mut payload = json!({
        "head": head,
        "gate": r.name,
        "reason": stop.as_ref().map(InfraStop::code),
        "why": stop_reason(r),
        "tail": without_home(&tail(&r.tail, 15)),
    });
    if let Some(InfraStop::Timeout { limit_s }) = stop {
        payload["limit_s"] = limit_s.into();
    }
    payload
}

/// Event for a verification that is run again because a gate was stopped for an infrastructure
/// reason (see [`is_environmental`]). Its payload is that of [`rerun_payload`].
pub const VERIFY_RERUN: &str = "run.verify_rerun";

/// Failed runs whose worker has finished again: the issue's latest run is `failed`, the issue is
/// `in-review` and a worker STATUS comment is newer than the run's `finished_at` (the latest
/// STATUS counts). `klobuk issue finish` only touches active runs, so without this the operator
/// would have to run `klobuk run verify` by hand. Timestamps have one-second resolution and the
/// comparison is strict: the STATUS that triggered the failed verification is never newer than it.
pub(crate) fn finished_again(store: &impl IssueStore) -> Result<Vec<(Run, Issue)>, AppError> {
    // runs come back ordered by start, so the last one per issue is its latest
    let mut latest: Vec<Run> = Vec::new();
    for run in store.runs(None, false)? {
        match latest.iter_mut().find(|r| r.issue_id == run.issue_id) {
            Some(slot) => *slot = run,
            None => latest.push(run),
        }
    }
    let mut again = Vec::new();
    for run in latest.into_iter().filter(|r| r.state == RunState::Failed) {
        let Some(finished_at) = run.finished_at.clone() else {
            continue;
        };
        let Some(issue) = store.get_issue(&run.issue_id)? else {
            continue;
        };
        if issue.status != Status::InReview {
            continue;
        }
        let status_at = store
            .comments(&run.issue_id)?
            .into_iter()
            .filter(|c| c.kind == CommentType::Status && c.author.starts_with("agent:"))
            .map(|c| c.created_at)
            .max();
        if status_at.is_some_and(|at| at > finished_at) {
            again.push((run, issue));
        }
    }
    Ok(again)
}

/// The issues of [`finished_again`]: the loop is on them, waiting for the gate slot.
pub(crate) fn reverifying(store: &impl IssueStore) -> Result<BTreeSet<IssueId>, AppError> {
    Ok(finished_again(store)?
        .into_iter()
        .map(|(run, _)| run.issue_id)
        .collect())
}

/// The `[commits]` rules broken by the commits the branch in `wt` adds, one line each; git is not
/// asked when no rule is on.
pub(crate) fn commit_breaches(ctx: &Ctx, wt: &Path) -> Result<Vec<String>, AppError> {
    let rules = &ctx.config.commits;
    if commits::describe(rules).is_empty() {
        return Ok(Vec::new());
    }
    let added = GitCli
        .added_commits(wt, &ctx.config.repo.default_branch)
        .map_err(vcs_err)?;
    Ok(commits::check(rules, &added))
}

/// A worker's verification waiting for its gates (`GateWhen::Verify`, in the run's worktree).
pub struct VerifyJob {
    /// The run as it was before the verification set it `verifying` (the transition starts there).
    pub run: Run,
    pub issue: Issue,
    pub wt: PathBuf,
    /// What the cheap checks before the gates found; the gates add their own.
    pub problems: Vec<String>,
    /// The `[commits]` rules the branch's commits break, one line each. Apart from `problems`: the
    /// worker is sent back for these as for a failed gate.
    pub commit_breaches: Vec<String>,
    pub changed: usize,
    /// The gates of the run, those that do not match the changed files marked as skipped.
    pub specs: Vec<GateSpec>,
    /// The commit the worktree was on when the gates started (`None` when git could not say).
    pub head: Option<String>,
    /// When the verification began, for its record.
    pub started_at: String,
}

/// A rebased merge-queue item waiting for its gates (`GateWhen::Merge`, in its worktree).
pub struct MergeJob {
    pub item: MergeItem,
    pub run: Option<Run>,
    pub wt: PathBuf,
    /// The gates of the run, those that do not match the changed files marked as skipped.
    pub specs: Vec<GateSpec>,
    /// The commit the rebase left, which the gates run on.
    pub head: Option<String>,
    pub started_at: String,
    /// The results are the verification's: no gate ran, so there is no run to record.
    pub reused: bool,
}

/// The check of the default branch after `item` was merged (`GateWhen::Main`, in the repository root).
/// `covered` are further merged items whose check was still pending: one run answers for all of them.
pub struct MainJob {
    pub item: MergeItem,
    pub head: String,
    pub covered: Vec<IssueId>,
    pub started_at: String,
}

/// What a gate run is for, with what the tick needs to conclude it once the gates are done.
pub enum Job {
    Verify(VerifyJob),
    Merge(MergeJob),
    Main(MainJob),
}

impl Job {
    pub fn kind(&self) -> &'static str {
        match self {
            Job::Verify(_) => "verify",
            Job::Merge(_) => "merge",
            Job::Main(_) => "main",
        }
    }

    pub fn issue(&self) -> &IssueId {
        match self {
            Job::Verify(j) => &j.run.issue_id,
            Job::Merge(j) => &j.item.issue_id,
            Job::Main(j) => &j.item.issue_id,
        }
    }
}

/// A gate run that is over: the job and what its gates reported (every gate that ran or was skipped,
/// none after the failed one).
pub struct Finished {
    pub job: Job,
    pub results: Vec<GateResult>,
}

/// The gate run in flight, as the tick report shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GateRun {
    /// `verify`, `merge` or `main`.
    pub kind: &'static str,
    pub issue: IssueId,
    /// The gate being run right now.
    pub gate: String,
    pub seconds: u64,
}

struct Running {
    job: Job,
    since: Instant,
    live: Arc<Mutex<GateLive>>,
    results: mpsc::Receiver<Vec<GateResult>>,
}

/// File (under `.factory/runs/`) the gate run in flight reports itself in, for the TUI: the gate thread
/// of `klobuk serve` lives in another process, so memory would show it nothing.
pub const GATE_LIVE_FILE: &str = "gate-live.json";

/// How many of the newest output lines of the gate in flight the file keeps.
const LIVE_TAIL_LINES: usize = 200;
/// The file is rewritten at most this often while the gate prints, and at least this often otherwise
/// (the heartbeat that tells a quiet gate from a dead loop).
const LIVE_WRITE_EVERY: Duration = Duration::from_millis(400);
const LIVE_HEARTBEAT: Duration = Duration::from_secs(2);
/// A file older than this was left by a loop that is gone. Longer than the longest pause a gate
/// takes between two heartbeats (the linker-lock reruns wait up to a minute).
pub const LIVE_STALE_S: i64 = 90;

/// A gate of the run in flight that is over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveGate {
    pub name: String,
    pub ok: bool,
    pub duration_ms: u64,
    /// The last lines of its output, as the gate result keeps them.
    pub tail: String,
}

/// The gate run in flight as the file [`GATE_LIVE_FILE`] says it: whose run it is, which gates it will
/// execute, the ones that are over, the one that runs (with the last lines it printed) and when each began.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateLive {
    /// `verify`, `merge` or `main`.
    pub kind: String,
    pub issue: IssueId,
    /// Every gate the run executes, in order (skipped gates are not among them).
    pub gates: Vec<String>,
    /// RFC 3339 UTC time the run started.
    pub started_at: String,
    /// The gate that runs now.
    pub gate: String,
    pub gate_started_at: String,
    /// The gates of this run that are over, in order.
    pub finished: Vec<LiveGate>,
    /// The newest lines the running gate printed (at most [`LIVE_TAIL_LINES`]).
    pub tail: String,
    /// When the file was written.
    pub updated_at: String,
}

impl GateLive {
    /// Whether the file is recent enough to be believed at `now` (RFC 3339). A file that was left by a
    /// loop that died is not.
    pub fn is_fresh(&self, now: &str) -> bool {
        match (
            OffsetDateTime::parse(now, &Rfc3339),
            OffsetDateTime::parse(&self.updated_at, &Rfc3339),
        ) {
            (Ok(now), Ok(at)) => (now - at).whole_seconds() <= LIVE_STALE_S,
            _ => false,
        }
    }
}

/// Where the gate run in flight reports itself under repository `root`.
pub fn gate_live_path(root: &Path) -> PathBuf {
    root.join(FACTORY_DIR).join(RUNS_DIR).join(GATE_LIVE_FILE)
}

/// The gate run in flight, from its file; `None` when there is none or it cannot be read. Staleness is
/// the caller's call ([`GateLive::is_fresh`]).
pub fn read_gate_live(root: &Path) -> Option<GateLive> {
    let text = std::fs::read_to_string(gate_live_path(root)).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// Writes the file in one rename, so a reader never sees half of it. A failure only costs the TUI its
/// live view; the gates must not depend on it.
fn write_gate_live(path: &Path, live: &GateLive) {
    let Ok(text) = serde_json::to_string(live) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The one place where a gate run can be in flight while `klobuk serve` goes on ticking. Gate runs are
/// heavy (a full `cargo test` fights over the linker and the antivirus), so there is room for one.
///
/// The thread behind a run executes the gate commands and nothing else: it holds no store, no `Ctx`
/// and no transaction. Everything that must be written (state, comments, events) is written by the tick
/// thread when `take_finished` hands the result over, so nothing but the thread itself lives only in
/// memory. A restart loses the thread and the store still says `gating`/`verifying`/pending, which
/// is what the recovery on the next start acts on.
#[derive(Default)]
pub struct GateSlot {
    running: Option<Running>,
    started: u64,
    /// Where the run in flight reports itself ([`GATE_LIVE_FILE`]); `None` reports nowhere.
    live_path: Option<PathBuf>,
}

fn gate_failure(name: &str, why: String) -> GateResult {
    GateResult {
        name: name.to_string(),
        ok: false,
        exit_code: None,
        duration_ms: 0,
        tail: why,
        attempts: 0,
        skipped: None,
    }
}

/// What the gate thread keeps of the run while it goes on, and writes to [`GATE_LIVE_FILE`].
struct LiveWriter {
    live: Arc<Mutex<GateLive>>,
    path: Option<PathBuf>,
    lines: VecDeque<String>,
    last_write: Instant,
    dirty: bool,
}

impl LiveWriter {
    fn write(&mut self) {
        let snapshot = {
            let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
            live.tail = self
                .lines
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            live.updated_at = now_rfc3339();
            live.clone()
        };
        if let Some(path) = &self.path {
            write_gate_live(path, &snapshot);
        }
        self.last_write = Instant::now();
        self.dirty = false;
    }

    fn event(&mut self, e: GateEvent) {
        match e {
            GateEvent::Started(name) => {
                {
                    let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
                    live.gate = name.to_string();
                    live.gate_started_at = now_rfc3339();
                }
                self.lines.clear();
                self.write();
            }
            GateEvent::Output(new) => {
                for line in new {
                    if self.lines.len() == LIVE_TAIL_LINES {
                        self.lines.pop_front();
                    }
                    self.lines.push_back(line.clone());
                    self.dirty = true;
                }
                let waited = self.last_write.elapsed();
                if (self.dirty && waited >= LIVE_WRITE_EVERY) || waited >= LIVE_HEARTBEAT {
                    self.write();
                }
            }
            GateEvent::Finished(r) => {
                self.live
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .finished
                    .push(LiveGate {
                        name: r.name.clone(),
                        ok: r.ok,
                        duration_ms: r.duration_ms,
                        tail: r.tail.clone(),
                    });
                self.lines.clear();
                self.write();
            }
        }
    }
}

impl GateSlot {
    /// A slot that reports nowhere (the tests; `klobuk serve` uses [`GateSlot::reporting_to`]).
    #[cfg(test)]
    pub fn new() -> Self {
        Self::default()
    }

    /// A slot whose run in flight reports itself in [`GATE_LIVE_FILE`] under `root`, for the TUI. A file
    /// a loop that died left behind is removed: nothing is in flight in a slot that has just been made.
    pub fn reporting_to(root: &Path) -> Self {
        let path = gate_live_path(root);
        let _ = std::fs::remove_file(&path);
        GateSlot {
            live_path: Some(path),
            ..Self::default()
        }
    }

    /// The run is over: its file goes, so nobody reads a gate that no longer runs.
    fn clear_live(&self) {
        if let Some(path) = &self.live_path {
            let _ = std::fs::remove_file(path);
        }
    }

    pub fn is_busy(&self) -> bool {
        self.running.is_some()
    }

    /// How many gate runs were started on this slot; a tick compares it before and after to learn
    /// whether it started one.
    pub fn started(&self) -> u64 {
        self.started
    }

    /// Starts `specs` in `cwd` on a new thread. With nothing to run (no gate, or only skipped ones),
    /// or when no thread can be had, the run is over at once and comes back as `Some`; the caller
    /// concludes it like any other. The slot must be free (`is_busy`): two gate runs at a time is what
    /// this type exists to prevent.
    pub fn start(&mut self, job: Job, specs: Vec<GateSpec>, cwd: PathBuf) -> Option<Finished> {
        assert!(!self.is_busy(), "a gate run is already in flight");
        let runs: Vec<String> = specs
            .iter()
            .filter(|s| s.skip.is_none())
            .map(|s| s.name.clone())
            .collect();
        let Some(first) = runs.first().cloned() else {
            // no command starts: this only writes down the skipped gates
            return Some(Finished {
                job,
                results: run_gates(&specs, &cwd),
            });
        };
        let (tx, results) = mpsc::channel();
        // the first gate is named before the thread exists, so the report never shows a run with no gate
        let now = now_rfc3339();
        let live = Arc::new(Mutex::new(GateLive {
            kind: job.kind().to_string(),
            issue: job.issue().clone(),
            gates: runs,
            started_at: now.clone(),
            gate: first,
            gate_started_at: now.clone(),
            finished: Vec::new(),
            tail: String::new(),
            updated_at: now,
        }));
        let mut writer = LiveWriter {
            live: Arc::clone(&live),
            path: self.live_path.clone(),
            lines: VecDeque::new(),
            last_write: Instant::now(),
            dirty: false,
        };
        writer.write();
        let spawned = thread::Builder::new().name("klobuk-gates".into()).spawn(move || {
            let results = run_gates_watched(&specs, &cwd, &mut |e| writer.event(e));
            let _ = tx.send(results);
        });
        if let Err(e) = spawned {
            self.clear_live();
            return Some(Finished {
                job,
                results: vec![gate_failure(
                    "gate runner",
                    format!("cannot start the gate thread: {e}"),
                )],
            });
        }
        self.started += 1;
        self.running = Some(Running {
            job,
            since: Instant::now(),
            live,
            results,
        });
        None
    }

    /// Whether the gate run in flight is a check of the default branch. It builds and tests the working
    /// tree of the repository root, which therefore must not change until it is over.
    pub fn checks_main(&self) -> bool {
        matches!(self.running.as_ref().map(|r| &r.job), Some(Job::Main(_)))
    }

    /// The gate run in flight, if any, once its gates are done; frees the slot.
    pub fn take_finished(&mut self) -> Option<Finished> {
        let results = match self.running.as_ref()?.results.try_recv() {
            Ok(results) => results,
            Err(TryRecvError::Empty) => return None,
            // the thread died without a word (a panic): that is a failed gate run, not a green one
            Err(TryRecvError::Disconnected) => {
                let name = self.current().map(|r| r.gate).unwrap_or_default();
                vec![gate_failure(
                    &name,
                    "the gate thread died before it reported".into(),
                )]
            }
        };
        let running = self.running.take()?;
        self.clear_live();
        Some(Finished {
            job: running.job,
            results,
        })
    }

    /// Blocks until the gate run in flight is over (each gate is bounded by its own `timeout_s`) and hands
    /// it over; frees the slot. `None` when nothing is in flight. For a loop that must not leave while a
    /// gate command is still running: the command is a child of this process and would outlive it.
    pub fn wait_finished(&mut self) -> Option<Finished> {
        let results = match self.running.as_ref()?.results.recv() {
            Ok(results) => results,
            Err(_) => {
                let name = self.current().map(|r| r.gate).unwrap_or_default();
                vec![gate_failure(
                    &name,
                    "the gate thread died before it reported".into(),
                )]
            }
        };
        let running = self.running.take()?;
        self.clear_live();
        Some(Finished {
            job: running.job,
            results,
        })
    }

    /// The gate run in flight: whose it is, which gate runs now and for how long the run has been going.
    pub fn current(&self) -> Option<GateRun> {
        let r = self.running.as_ref()?;
        Some(GateRun {
            kind: r.job.kind(),
            issue: r.job.issue().clone(),
            gate: r.live.lock().unwrap_or_else(PoisonError::into_inner).gate.clone(),
            seconds: r.since.elapsed().as_secs(),
        })
    }
}

/// Body lines of every `Open questions` heading (any level, case-insensitive, optional trailing colon)
/// that hold real content. A section that only says "None" (or `n/a`, `-`, ...) counts as empty.
pub(crate) fn open_questions(report: &str) -> Vec<String> {
    fn heading(line: &str) -> Option<&str> {
        let t = line.trim_start();
        let rest = t.trim_start_matches('#');
        let level = t.len() - rest.len();
        ((1..=6).contains(&level) && rest.starts_with(char::is_whitespace))
            .then(|| rest.trim().trim_end_matches(':').trim())
    }
    fn is_none(line: &str) -> bool {
        let t = line
            .trim()
            .trim_start_matches(['-', '*', '+'])
            .trim()
            .trim_end_matches(['.', '!'])
            .to_lowercase();
        matches!(
            t.as_str(),
            "" | "none" | "n/a" | "na" | "nothing" | "no" | "no open questions" | "brak"
        )
    }
    let mut out = Vec::new();
    let mut inside = false;
    for line in report.lines() {
        if let Some(h) = heading(line) {
            inside = h.eq_ignore_ascii_case("open questions");
        } else if inside && !is_none(line) {
            out.push(line.trim_end().to_string());
        }
    }
    out
}

/// The last `n` lines of a gate's output for a message. klobuk's own line about why it stopped the
/// gate stays even when the failed tests listed after it push it out.
pub fn cut_output(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let (cut_off, kept) = lines.split_at(lines.len().saturating_sub(n));
    let stop = cut_off.iter().rev().find(|l| {
        l.starts_with("[klobuk] gate `") && (l.contains("` killed: ") || l.contains("` gives up: "))
    });
    let mut out: Vec<&str> = stop.into_iter().copied().collect();
    out.extend_from_slice(kept);
    out.join("\n")
}

impl Worker<'_> {
    /// The run that waits longest for its verification: an active run whose worker has finished
    /// (issue `in-review`, which includes a run a stopped `klobuk serve` left `verifying`), else a failed
    /// run whose worker has finished again.
    pub(crate) fn next_to_verify(&self) -> Result<Option<(Run, Issue)>, AppError> {
        let store = &self.ctx.store;
        for run in store.runs(None, true)? {
            if run.state == RunState::Starting {
                continue;
            }
            let Some(issue) = store.get_issue(&run.issue_id)? else {
                continue;
            };
            if issue.status == Status::InReview {
                return Ok(Some((run, issue)));
            }
        }
        Ok(finished_again(&self.ctx.store)?.into_iter().next())
    }

    /// Hands the next run that waits for verification to the gate slot (if it is free): the cheap checks
    /// run now, the gates in the background. A verification with no gates to run is over at once, and
    /// the next run gets its turn. Returns the verifications that ended in this call.
    pub fn start_verification(&self, slot: &mut GateSlot) -> Result<Vec<Transition>, AppError> {
        let mut ended = Vec::new();
        while !slot.is_busy() {
            let Some((run, issue)) = self.next_to_verify()? else {
                break;
            };
            let job = self.verify_prepare(&run, &issue)?;
            let wt = job.wt.clone();
            let specs = job.specs.clone();
            let Some(finished) = slot.start(Job::Verify(job), specs, wt) else {
                break;
            };
            let Job::Verify(job) = finished.job else {
                unreachable!("the slot hands back the job it was given");
            };
            ended.push(self.verify_conclude(job, finished.results)?);
        }
        Ok(ended)
    }

    /// The end of a verification whose gates have run, on the gate slot or inline. `None` when the run
    /// is no longer `verifying` (the operator aborted it while the gates ran): its result belongs to
    /// nobody.
    pub fn conclude_verification(
        &self,
        job: VerifyJob,
        results: Vec<GateResult>,
    ) -> Result<Option<Transition>, AppError> {
        let still_verifying = self
            .ctx
            .store
            .get_run(&job.run.id)?
            .is_some_and(|r| r.state == RunState::Verifying);
        if !still_verifying {
            // the gates did run: the result belongs to no run state, but it is history
            record_verification(self.ctx, &job, &results);
            return Ok(None);
        }
        self.verify_conclude(job, results).map(Some)
    }

    /// Operator-triggered rerun of the verification `watch` performs. State checks come first and
    /// are conflicts (exit 3); only `failed`, `finishing` and `verifying` runs reach the gates.
    pub fn verify_issue(&self, id: &IssueId) -> Result<Transition, AppError> {
        let store = &self.ctx.store;
        let issue = store
            .get_issue(id)?
            .ok_or_else(|| AppError::not_found(format!("issue {id}")))?;
        let run = store
            .runs(Some(id), false)?
            .into_iter()
            .last()
            .ok_or_else(|| AppError::conflict("no run to verify"))?;
        match run.state {
            RunState::Succeeded => Err(AppError::conflict("already verified and queued")),
            RunState::Starting
            | RunState::Working
            | RunState::Blocked
            | RunState::Stalled
            | RunState::OverBudget => Err(AppError::conflict(
                "worker still active; wait for `klobuk issue finish` or `klobuk run abort`",
            )),
            RunState::Aborted => Err(AppError::conflict("run was aborted; dispatch again")),
            RunState::Failed | RunState::Finishing | RunState::Verifying => {
                match self.verify(&run, &issue)? {
                    Some(t) => Ok(t),
                    None => {
                        let now = store.get_run(&run.id)?.map_or(run.state, |r| r.state);
                        Err(AppError::conflict(format!(
                            "run {} changed while it was verified: it is now `{now}`; the result of the \
                         verification was not applied",
                            run.id
                        )))
                    }
                }
            }
        }
    }

    /// Copy the worker's report to `<root>/.factory/runs/<run-id>/report.md` (the worktree copy dies
    /// with `lane clean`) and return its text. The error string becomes a verification problem.
    fn archive_report(&self, run: &Run, wt_abs: &Path) -> Result<String, String> {
        let src = match &run.report_path {
            Some(p) if Path::new(p).is_absolute() => PathBuf::from(p),
            Some(p) => wt_abs.join(p),
            None => Self::runs_dir(wt_abs, &run.issue_id).join("report.md"),
        };
        let text = std::fs::read(&src).map_err(|e| format!("report {} is unreadable: {e}", src.display()))?;
        let dest_dir = self.ctx.root.join(FACTORY_DIR).join(RUNS_DIR).join(&run.id);
        std::fs::create_dir_all(&dest_dir)
            .and_then(|_| std::fs::write(dest_dir.join("report.md"), &text))
            .map_err(|e| format!("cannot archive the report to {}: {e}", dest_dir.display()))?;
        Ok(String::from_utf8_lossy(&text).into_owned())
    }

    /// Independent verification after the worker's finish ritual, gates included, in this thread.
    /// `None` as in [`Worker::conclude_verification`].
    pub(super) fn verify(&self, run: &Run, issue: &Issue) -> Result<Option<Transition>, AppError> {
        // a verification stopped by the infrastructure comes back as `verifying` and runs once more
        // (`verify_conclude` allows that once per commit, so the loop ends after at most two runs)
        loop {
            let job = self.verify_prepare(run, issue)?;
            let results = run_gates(&job.specs, &job.wt);
            let t = self.conclude_verification(job, results)?;
            if t.as_ref().is_none_or(|t| t.to != RunState::Verifying) {
                return Ok(t);
            }
        }
    }

    /// The cheap part of a verification: the run goes `verifying`, then the report, the worktree and the
    /// scope are checked. What the checks found travels with the job; the gates come next.
    fn verify_prepare(&self, run: &Run, issue: &Issue) -> Result<VerifyJob, AppError> {
        let wt_abs = self.ctx.root.join(&run.worktree);
        let mut problems: Vec<String> = Vec::new();
        let started_at = now_rfc3339();
        self.set_state(run, RunState::Verifying, None)?;
        // The report first: whatever else fails, the human gets the worker's own account of the run.
        match self.archive_report(run, &wt_abs) {
            Ok(text) => {
                let open = open_questions(&text);
                if !open.is_empty() {
                    problems.push(format!(
                        "report has unresolved open questions (ask them as QUESTION comments and finish again):\n{}",
                        open.join("\n")
                    ));
                }
            }
            Err(e) => problems.push(e),
        }
        let dirty = self.vcs.status_porcelain(&wt_abs).map_err(vcs_err)?;
        if !dirty.is_empty() {
            problems.push(format!("uncommitted changes in worktree: {}", dirty.join(", ")));
        }
        // Against the default branch, not `run.base_sha`: `changed_files` takes the merge-base with HEAD, and
        // after the merge queue rebased the branch the stored base predates that rebase, so main's own
        // commits would be counted as the worker's.
        let changed = self
            .vcs
            .changed_files(&wt_abs, &self.ctx.config.repo.default_branch);
        // what `[[gate]] paths` is matched against; unknown (`None`) makes every gate run
        let touched = changed.as_ref().ok().and_then(|_| {
            self.vcs
                .touched_files(&wt_abs, &self.ctx.config.repo.default_branch)
                .ok()
        });
        let specs = stage_specs(&self.ctx.config.gates, GateWhen::Verify, touched.as_deref());
        match &changed {
            Ok(changed) => {
                if changed.is_empty() {
                    problems.push("no committed changes since the base".into());
                }
                let outside = files_outside_scope(changed, &issue.file_scope);
                if !outside.is_empty() {
                    problems.push(format!(
                        "files outside scope [{}]: {}",
                        issue.file_scope.join(", "),
                        outside.join(", ")
                    ));
                }
            }
            // the gates still run, all of them, so the worker learns what else is wrong
            Err(e) => problems.push(without_home(&format!(
                "cannot list the files the branch changed, so the file scope is unchecked: {e}"
            ))),
        }
        let commit_breaches = commit_breaches(self.ctx, &wt_abs)?;
        let head = self.vcs.head(&wt_abs).ok();
        Ok(VerifyJob {
            run: run.clone(),
            issue: issue.clone(),
            wt: wt_abs,
            problems,
            commit_breaches,
            changed: changed.map_or(0, |c| c.len()),
            specs,
            head,
            started_at,
        })
    }

    /// The end of a verification: the gates' verdict joins the problems of the cheap checks, and the
    /// run is `succeeded` (and queued for merge) or `failed` (with a BLOCKER).
    fn verify_conclude(&self, job: VerifyJob, results: Vec<GateResult>) -> Result<Transition, AppError> {
        record_verification(self.ctx, &job, &results);
        let VerifyJob {
            run,
            issue,
            mut problems,
            commit_breaches,
            changed,
            head,
            ..
        } = job;
        let (run, issue) = (&run, &issue);
        // A gate stopped by the infrastructure (timeout, slow-test stop, linker lock) says nothing about the
        // code: the verification runs once more by itself, on the same commit. Its second stop is a failure.
        let stopped = results.iter().find(|r| r.failed() && is_environmental(r));
        let mut rerun_used = false;
        // no rerun when a commit rule is broken: the worker is sent back anyway and every gate runs again
        if let Some(stopped) = stopped.filter(|_| problems.is_empty() && commit_breaches.is_empty()) {
            let head_now = head.clone().unwrap_or_default();
            rerun_used = events_of(self.ctx, &run.issue_id, &[VERIFY_RERUN])?
                .iter()
                .any(|e| {
                    e.run_id.as_deref() == Some(run.id.as_str()) && e.payload["head"] == head_now.as_str()
                });
            if !rerun_used {
                self.ctx.store.append_event(&NewEvent {
                    kind: VERIFY_RERUN.into(),
                    issue_id: Some(run.issue_id.clone()),
                    run_id: Some(run.id.clone()),
                    actor: Some(LANE_ORCHESTRATOR.into()),
                    payload: rerun_payload(stopped, &head_now),
                })?;
                return Ok(Transition {
                    run_id: run.id.clone(),
                    issue_id: run.issue_id.clone(),
                    from: run.state,
                    to: RunState::Verifying,
                    detail: format!(
                        "gate `{}` was stopped for an infrastructure reason ({}); the verification runs again",
                        stopped.name,
                        stop_reason(stopped).unwrap_or_default()
                    ),
                });
            }
        }
        // a gate that really failed or a broken commit rule, with nothing else wrong, is the worker's to
        // fix: it is idle in its pane
        let mut not_sent = None;
        let bad_gate = results
            .iter()
            .find(|r| r.failed())
            .filter(|r| !is_environmental(r));
        let bad_gate_name = bad_gate.map_or("", |bad| bad.name.as_str());
        let failure = if !problems.is_empty() {
            None
        } else if !commit_breaches.is_empty() {
            let mut evidence = commit_breaches.join("\n");
            let mut headline =
                "in your verification after `klobuk issue finish` the commit rules were not met".to_string();
            if let Some(bad) = bad_gate {
                evidence.push_str(&format!("\n\ngate `{}`:\n{}", bad.name, tail(&bad.tail, 40)));
                headline.push_str(&format!(" and the gate `{}` failed", bad.name));
            }
            Some(Failure {
                fix: Fix::Commits {
                    gate_failed: bad_gate.is_some(),
                },
                headline,
                evidence,
            })
        } else {
            bad_gate.map(|bad| Failure {
                fix: Fix::Gate,
                headline: format!(
                    "in your verification after `klobuk issue finish` the gate `{}` failed",
                    bad.name
                ),
                evidence: tail(&bad.tail, 40),
            })
        };
        if let Some(failure) = failure {
            match self.send_back_fix(&run.issue_id, &failure)? {
                Ok(sent) => {
                    return Ok(Transition {
                        run_id: sent.id,
                        issue_id: run.issue_id.clone(),
                        from: run.state,
                        to: RunState::Working,
                        detail: match failure.fix {
                            Fix::Gate => format!("gate `{}` failed; sent back to the worker", bad_gate_name),
                            _ => format!("{}; sent back to the worker", failure.headline),
                        },
                    })
                }
                Err(why) => not_sent = Some(why),
            }
        }
        problems.extend(commit_breaches);
        for r in results.iter().filter(|r| r.failed()) {
            let why = match stop_reason(r) {
                None => String::new(),
                Some(reason) => {
                    let again = if rerun_used {
                        ", and again when the verification ran a second time"
                    } else {
                        ""
                    };
                    format!(" It was stopped for an infrastructure reason, not for a code failure{again}. Reason: {reason}.")
                }
            };
            problems.push(format!(
                "gate `{}` failed (exit {:?}):{why}\n{}",
                r.name,
                r.exit_code,
                cut_output(&r.tail, 15)
            ));
        }
        if problems.is_empty() {
            let r = self.set_state(run, RunState::Succeeded, Some("verified".into()))?;
            self.ctx
                .store
                .set_status(&run.issue_id, Status::Validating, LANE_ORCHESTRATOR)?;
            // What the queue needs to skip these gates later: the commit they passed on, with their results.
            if let Some(head) = head {
                self.ctx.store.append_event(&NewEvent {
                    kind: RUN_VERIFIED.into(),
                    issue_id: Some(run.issue_id.clone()),
                    run_id: Some(run.id.clone()),
                    actor: Some(LANE_ORCHESTRATOR.into()),
                    payload: json!({ "head": head, "gates": results }),
                })?;
            }
            // A branch that is already queued (an earlier verification, or `merge enqueue` by hand) is
            // reused: a second `enqueue_merge` would be a conflict that aborts the whole tick. An item
            // that `failed` is the one a reviewer's `changes` verdict left behind while the worker fixed
            // the findings: the worker is done and verified, so it is queued again without a command.
            let existing = self
                .ctx
                .store
                .merge_queue()?
                .into_iter()
                .find(|m| m.issue_id == run.issue_id && !m.state.is_terminal());
            match existing {
                None => {
                    self.ctx
                        .store
                        .enqueue_merge(&run.issue_id, Some(&run.id), &run.branch)?;
                }
                Some(m) if m.state == MergeState::Failed => {
                    self.ctx.store.update_merge(
                        m.id,
                        &MergePatch {
                            state: Some(MergeState::Queued),
                            last_error: Some(None),
                            ..MergePatch::default()
                        },
                    )?;
                    self.ctx.store.append_event(&NewEvent {
                        kind: "merge.requeued".into(),
                        issue_id: Some(run.issue_id.clone()),
                        run_id: Some(run.id.clone()),
                        actor: Some(LANE_ORCHESTRATOR.into()),
                        payload: json!({ "reason": "worker_finished_again", "branch": m.branch }),
                    })?;
                }
                Some(_) => {}
            }
            let _ = self.rt.notify(
                &format!("klobuk {} verified", run.issue_id),
                &format!("{} queued for merge", issue.title),
                Some("done"),
            );
            Ok(Transition {
                run_id: r.id,
                issue_id: run.issue_id.clone(),
                from: run.state,
                to: RunState::Succeeded,
                detail: verified_detail(changed, &results),
            })
        } else {
            let reason = problems.join("\n");
            self.set_state(run, RunState::Failed, Some(reason.clone()))?;
            self.ctx
                .store
                .set_status(&run.issue_id, Status::Blocked, LANE_ORCHESTRATOR)?;
            let note = not_sent.map_or(String::new(), |why| {
                format!("The worker was not sent back: {why}.\n\n")
            });
            self.blocker(
                run,
                format!(
                    "Verification of {} failed:\n{reason}\n\n{note}Fix in the worktree ({}) and re-run `klobuk issue finish`, or \
                     `klobuk run abort {}`.",
                    run.issue_id, run.worktree, run.issue_id
                ),
            )?;
            Ok(Transition {
                run_id: run.id.clone(),
                issue_id: run.issue_id.clone(),
                from: run.state,
                to: RunState::Failed,
                detail: reason,
            })
        }
    }
}

/// What a green verification says about itself: skipped gates are counted apart from the ones that ran.
fn verified_detail(changed: usize, results: &[GateResult]) -> String {
    let skipped = results.iter().filter(|r| r.skipped.is_some()).count();
    let mut detail = format!("{changed} files, {} gates", results.len() - skipped);
    if skipped > 0 {
        detail.push_str(&format!(", {skipped} skipped"));
    }
    detail
}

/// Writes a finished validation run to the history. Best effort: a run that cannot be recorded is
/// reported on stderr and never changes what happens to the task.
pub fn record_validation(ctx: &Ctx, v: NewValidation) {
    if let Err(e) = ctx.store.record_validation(&v) {
        let text = format!("klobuk: cannot record the {} run of {}: {e}", v.kind, v.issue_id);
        telemetry::message(Level::Warn, Some(&v.issue_id), v.run_id.as_deref(), &text);
    }
}

/// The verdict of a gate run for its record: the first reason it is not green.
pub fn gate_note(results: &[GateResult]) -> Option<String> {
    results.iter().find(|r| r.failed()).map(|r| match stop_reason(r) {
        Some(why) => format!("gate `{}` failed: {why}", r.name),
        None => format!("gate `{}` failed", r.name),
    })
}

fn record_verification(ctx: &Ctx, job: &VerifyJob, results: &[GateResult]) {
    let note = job
        .problems
        .first()
        .or_else(|| job.commit_breaches.first())
        .and_then(|p| p.lines().next())
        .map(str::to_string)
        .or_else(|| gate_note(results));
    record_validation(
        ctx,
        NewValidation {
            issue_id: job.run.issue_id.clone(),
            run_id: Some(job.run.id.clone()),
            kind: ValidationKind::Verify,
            attempt: None,
            head: job.head.clone(),
            started_at: job.started_at.clone(),
            ok: note.is_none(),
            note,
            gates: results.to_vec(),
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate_result(exit_code: Option<i32>, tail: &str) -> GateResult {
        GateResult {
            name: "clippy".into(),
            ok: false,
            exit_code,
            duration_ms: 1,
            tail: tail.into(),
            attempts: 1,
            skipped: None,
        }
    }

    #[test]
    fn only_a_timeout_or_a_linker_lock_is_not_the_workers_to_fix() {
        let lock = "LINK : fatal error LNK1104: cannot open file \"D:/x/deps/a.exe\"";
        assert!(
            is_environmental(&gate_result(None, "")),
            "no exit code: the gate timed out"
        );
        assert!(is_environmental(&gate_result(Some(101), lock)));
        assert!(is_environmental(&gate_result(
            Some(1),
            &format!("error: linking with `link.exe` failed\n{lock}")
        )));
        assert!(!is_environmental(&gate_result(Some(101), "test a::b ... FAILED")));
        assert!(!is_environmental(&gate_result(
            Some(1),
            "error: this boolean expression can be simplified"
        )));
    }

    #[test]
    fn open_questions_reads_only_real_content_under_the_heading() {
        assert!(open_questions("# done\n\n## Open questions\n\nNone.\n").is_empty());
        assert!(open_questions("## Open questions:\n- n/a\n\n## Notes\nfine\n").is_empty());
        assert!(
            open_questions("## Notes\n- should we?\n").is_empty(),
            "other sections are ignored"
        );
        assert_eq!(
            open_questions("# r\n### OPEN QUESTIONS\n- one?\n- two?\n## Next\nx\n"),
            ["- one?", "- two?"]
        );
        assert_eq!(
            open_questions("## Open Questions\nWhich crate?"),
            ["Which crate?"]
        );
        assert!(
            open_questions("#hashtag open questions\nx").is_empty(),
            "a heading needs a space after #"
        );
    }
}

#[cfg(test)]
mod gate_slot_tests {
    use super::*;

    fn spec(name: &str, code: &str) -> GateSpec {
        GateSpec {
            name: name.to_string(),
            cmd: vec!["python".into(), "-c".into(), code.into()],
            timeout_s: 60,
            shell: None,
            slow_tests: None,
            slow_after_s: None,
            skip: None,
        }
    }

    fn job(id: u32) -> Job {
        Job::Merge(MergeJob {
            item: MergeItem {
                id: i64::from(id),
                issue_id: format!("asf-{id}").parse().unwrap(),
                run_id: None,
                branch: format!("feat/asf-{id}"),
                state: MergeState::Gating,
                attempts: 1,
                head_sha: None,
                rebased_onto: None,
                pr_url: None,
                gate_results: Vec::new(),
                last_error: None,
                enqueued_at: String::new(),
                updated_at: String::new(),
            },
            run: None,
            wt: PathBuf::new(),
            specs: Vec::new(),
            head: None,
            started_at: String::new(),
            reused: false,
        })
    }

    /// Polls the slot until its run is over. The limit is generous on purpose: each gate starts a
    /// `python` process, and a merge queue gate run executes the whole suite on a loaded machine
    /// (15 s was not enough there, asf-167); a broken slot still fails, only later.
    fn wait(slot: &mut GateSlot) -> Finished {
        let until = Instant::now() + Duration::from_secs(90);
        loop {
            if let Some(f) = slot.take_finished() {
                return f;
            }
            assert!(Instant::now() < until, "the gate run never finished");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_run_of_only_skipped_gates_is_over_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut skipped = spec("web", "raise SystemExit(1)");
        skipped.skip = Some("why".into());
        let mut slot = GateSlot::new();
        let done = slot
            .start(job(4), vec![skipped], dir.path().to_path_buf())
            .expect("nothing to wait for");
        assert_eq!(done.results, [GateResult::skipped("web", "why")]);
        assert!(!slot.is_busy());
        assert_eq!(slot.started(), 0);
    }

    #[test]
    fn a_run_names_the_gate_in_flight_and_hands_over_its_results() {
        let dir = tempfile::tempdir().unwrap();
        let release = dir.path().join("release");
        let hold = format!(
            "import os, time\nwhile not os.path.exists({:?}):\n    time.sleep(0.05)",
            release.to_string_lossy().replace('\\', "/")
        );
        let mut slot = GateSlot::new();
        assert!(!slot.is_busy() && slot.current().is_none());
        assert!(slot
            .start(job(4), vec![spec("hold", &hold)], dir.path().to_path_buf())
            .is_none());
        assert!(slot.is_busy());
        assert_eq!(slot.started(), 1);
        let now = slot.current().unwrap();
        assert_eq!(
            (now.kind, now.issue.to_string(), now.gate.as_str()),
            ("merge", "asf-4".into(), "hold")
        );
        assert!(slot.take_finished().is_none(), "the gate is still waiting");

        std::fs::write(&release, "").unwrap();
        let done = wait(&mut slot);
        assert_eq!(done.job.issue().to_string(), "asf-4");
        assert_eq!(done.results.len(), 1);
        assert!(done.results[0].ok, "{:?}", done.results);
        assert!(
            !slot.is_busy() && slot.current().is_none(),
            "the slot is free again"
        );
    }

    #[test]
    fn waiting_for_the_run_in_flight_hands_over_its_results_and_frees_the_slot() {
        let dir = tempfile::tempdir().unwrap();
        let mut slot = GateSlot::new();
        assert!(
            slot.wait_finished().is_none(),
            "nothing in flight, nothing to wait for"
        );
        let slow = spec("slow", "import time; time.sleep(1)");
        assert!(slot.start(job(7), vec![slow], dir.path().to_path_buf()).is_none());
        let done = slot.wait_finished().expect("the run in flight");
        assert_eq!(done.job.issue().to_string(), "asf-7");
        assert!(done.results[0].ok, "{:?}", done.results);
        assert!(!slot.is_busy());
    }

    #[test]
    fn gates_run_in_order_and_stop_at_the_first_failure() {
        let dir = tempfile::tempdir().unwrap();
        let mut slot = GateSlot::new();
        let specs = vec![
            spec("one", "pass"),
            spec("two", "import sys; sys.exit(3)"),
            spec("three", "pass"),
        ];
        assert!(slot.start(job(1), specs, dir.path().to_path_buf()).is_none());
        let done = wait(&mut slot);
        let names: Vec<_> = done.results.iter().map(|r| (r.name.as_str(), r.ok)).collect();
        assert_eq!(names, [("one", true), ("two", false)]);
        assert_eq!(done.results[1].exit_code, Some(3));
    }

    #[test]
    fn a_run_without_gates_is_over_at_once_and_takes_no_slot() {
        let mut slot = GateSlot::new();
        let done = slot
            .start(job(2), Vec::new(), PathBuf::new())
            .expect("nothing to wait for");
        assert!(done.results.is_empty());
        assert!(!slot.is_busy());
        assert_eq!(slot.started(), 0);
    }

    #[test]
    #[should_panic(expected = "already in flight")]
    fn a_second_run_is_refused_while_one_is_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let mut slot = GateSlot::new();
        let slow = spec("slow", "import time; time.sleep(3)");
        let _ = slot.start(job(1), vec![slow.clone()], dir.path().to_path_buf());
        let _ = slot.start(job(2), vec![slow], dir.path().to_path_buf());
    }

    /// Polls `read` until it returns `Some`, for at most 60 s.
    fn until<T>(mut read: impl FnMut() -> Option<T>) -> T {
        let limit = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(v) = read() {
                return v;
            }
            assert!(Instant::now() < limit, "the condition never came true");
            thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn a_reporting_slot_writes_the_gate_in_flight_its_finished_gates_and_its_output_and_removes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let release = root.join("release");
        let hold = format!(
            "import os, time
print('compiling', flush=True)
while not os.path.exists({:?}):
    time.sleep(0.05)",
            release.to_string_lossy().replace('\\', "/")
        );
        let stale = gate_live_path(root);
        std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
        std::fs::write(&stale, "left by a loop that died").unwrap();
        let mut slot = GateSlot::reporting_to(root);
        assert!(!stale.exists(), "a fresh slot removes what a dead loop left");
        let specs = vec![spec("fmt", "pass"), spec("test", &hold), spec("last", "pass")];
        assert!(slot.start(job(9), specs, root.to_path_buf()).is_none());

        // the second gate is the one in flight, the first one is over, and the output so far is there
        let live = until(|| {
            read_gate_live(root)
                .filter(|l| l.gate == "test" && l.tail.contains("compiling") && l.finished.len() == 1)
        });
        assert_eq!(
            (live.kind.as_str(), live.issue.to_string()),
            ("merge", "asf-9".to_string())
        );
        assert_eq!(live.gates, ["fmt", "test", "last"]);
        assert_eq!(
            (live.finished[0].name.as_str(), live.finished[0].ok),
            ("fmt", true)
        );
        assert!(live.is_fresh(&now_rfc3339()));
        assert!(
            !GateLive {
                updated_at: "2020-01-01T00:00:00Z".into(),
                ..live.clone()
            }
            .is_fresh(&now_rfc3339()),
            "a file nobody has touched for years is stale"
        );

        std::fs::write(&release, "").unwrap();
        let done = wait(&mut slot);
        assert_eq!(done.results.len(), 3);
        assert!(
            !stale.exists(),
            "nothing is in flight any more, so nothing is reported"
        );
    }

    #[test]
    fn a_slot_that_reports_nowhere_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut slot = GateSlot::new();
        assert!(slot
            .start(job(3), vec![spec("one", "pass")], dir.path().to_path_buf())
            .is_none());
        wait(&mut slot);
        assert!(!gate_live_path(dir.path()).exists());
    }
}
