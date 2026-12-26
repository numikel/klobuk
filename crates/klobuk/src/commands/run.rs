//! `klobuk run …` — allocation plan and worker lifecycle.

use klobuk_core::scheduler::{self, AllocationPlan, RunCounts, SchedulerInput};
use klobuk_core::{
    permission_lines, permission_summary, visible_controls, visible_document, IssueFilter, IssueId,
    IssueStore, PermissionAnswer, PermissionState, Run, RunState, LANE_HUMAN, LANE_ORCHESTRATOR,
};
use serde::Serialize;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::repo::{blocked_merge, check_uncommitted, warning_text};
use crate::cli::{Cli, PermitAnswer, RunCmd};
use crate::ctx::{Ctx, FACTORY_DIR};
use crate::git;
use crate::output::{AppError, Rendered};
use crate::worker::{self, Worker, RUNS_DIR};

#[derive(Serialize)]
struct PlanView {
    #[serde(flatten)]
    plan: AllocationPlan,
    /// `[scheduler] max_parallel` from config.
    capacity: usize,
    /// Worker runs at work (they use up `capacity`; a claim without an active run does not).
    running: usize,
    /// Worker runs that wait for the owner; they take no slot.
    waiting: usize,
    /// `[scheduler] max_waiting` from config: with this many `waiting` no new worker starts.
    max_waiting: usize,
    /// `[review] max_parallel` from config.
    review_capacity: usize,
    /// Active reviewer runs (they use up `review_capacity`, never worker slots).
    reviewers_running: usize,
}

pub fn run(cli: &Cli, cmd: &RunCmd) -> Result<Rendered, AppError> {
    let ctx = Ctx::load(cli)?;
    match cmd {
        RunCmd::Plan => plan(&ctx),
        RunCmd::Start { id, approve } => {
            let w = Worker::new(&ctx)?;
            // said before the start: a launch can take a while, and a failed one still needs it said
            let uncommitted = check_uncommitted(&ctx);
            let blocked: Vec<_> = ctx
                .store
                .get_issue(id)?
                .and_then(|issue| blocked_merge(uncommitted.as_ref(), &issue))
                .into_iter()
                .collect();
            if let Some(u) = &uncommitted {
                eprintln!("klobuk: {}", warning_text(u, &blocked));
            }
            let res = w.start(id, approve.as_deref())?;
            let text = format!(
                "{} started: run {} in {} (workspace {}, pane {}){}",
                res.run.issue_id,
                res.run.id,
                res.run.worktree,
                res.workspace_id,
                res.pane_id,
                if res.trusted {
                    " [trust dialog answered]"
                } else {
                    ""
                }
            );
            let mut out = worker::start_json(&res);
            out["uncommitted"] = serde_json::json!(uncommitted);
            out["blocked_merges"] = serde_json::json!(blocked);
            Rendered::new(&out, text)
        }
        RunCmd::List => {
            let runs = Worker::new(&ctx)?.list()?;
            let asks = super::remind::owner_asks(&ctx.store, &runs)?;
            let text = if runs.is_empty() {
                "no runs".to_string()
            } else {
                runs.iter()
                    .map(|r| {
                        let mut line = worker::run_line(r);
                        if asks.contains_key(&r.issue_id) && r.state == RunState::Blocked {
                            line.push_str(&format!(
                                "\n    waits for you: `klobuk run reply {} \"<text>\"`; the worker goes on after it",
                                r.issue_id
                            ));
                        }
                        line
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Rendered::new(&runs, text)
        }
        RunCmd::Show { id } => {
            let mut s = Worker::new(&ctx)?.show(id)?;
            // the stored path is the one the worker gave, inside a worktree that the merge removes
            s.run.report_path = archived(&ctx, &s.run, ArchiveKind::Report).map(|f| f.path);
            let report = s
                .run
                .report_path
                .clone()
                .unwrap_or_else(|| format!("none archived for attempt {}", s.run.attempt));
            let text = format!(
                "{}\nagent: {}\nreport: {report}",
                worker::run_line(&s.run),
                s.agent
                    .as_ref()
                    .map(|a| a.state.to_string())
                    .unwrap_or_else(|| "unknown".into())
            );
            Rendered::new(&s, text)
        }
        RunCmd::Report {
            id,
            attempt,
            path,
            list,
        } => {
            if *list {
                list_archive(&ctx, id)
            } else {
                report(&ctx, id, *attempt, *path)
            }
        }
        RunCmd::Reply { id, text, budget } => {
            let w = Worker::new(&ctx)?;
            // Raised before the prompt goes out: the worker's next hook call must already see the new limit.
            let raised = budget.map(|usd| raise_budget(&ctx, id, usd)).transpose()?;
            let r = w.reply(id, text)?;
            let note = raised.map(|b| format!("; {}", b.text())).unwrap_or_default();
            Rendered::new(&r, format!("sent to {} ({}){note}", r.issue_id, r.state))
        }
        RunCmd::Permit { id: None, .. } => list_permissions(&ctx),
        RunCmd::Permit {
            id: Some(id),
            answer,
            reason,
        } => permit(&ctx, *id, *answer, reason.as_deref()),
        RunCmd::Budget { id, usd } => {
            let b = raise_budget(&ctx, id, *usd)?;
            let text = b.text();
            Rendered::new(&b, text)
        }
        RunCmd::Keys { id, keys } => {
            let r = Worker::new(&ctx)?.keys(id, keys)?;
            Rendered::new(&r, format!("keys sent to {} ({})", r.issue_id, r.state))
        }
        RunCmd::Nudge { id } => {
            let r = Worker::new(&ctx)?.nudge(id)?;
            Rendered::new(&r, format!("nudged {} ({})", r.issue_id, r.state))
        }
        RunCmd::Abort { id } => {
            let r = Worker::new(&ctx)?.abort(id)?;
            Rendered::new(
                &r,
                format!("{} aborted (claim released, worktree kept)", r.issue_id),
            )
        }
        RunCmd::Verify { id } => {
            let t = Worker::new(&ctx)?.verify_issue(id)?;
            let text = format!(
                "{} {} -> {}: {}",
                t.issue_id,
                t.from,
                t.to,
                t.detail.lines().next().unwrap_or("")
            );
            Rendered::new(&t, text)
        }
        RunCmd::Watch { once: _ } => {
            let w = Worker::new(&ctx)?.watch()?;
            let text = worker::transitions_text(&w);
            Rendered::new(&w, text)
        }
    }
}

#[derive(Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum ArchiveKind {
    Report,
    Checklist,
    ReviewBrief,
}

impl ArchiveKind {
    const ALL: [ArchiveKind; 3] = [Self::Report, Self::Checklist, Self::ReviewBrief];

    /// The file under `.factory/runs/<run id>/`.
    fn file_name(self) -> &'static str {
        match self {
            Self::Report => "report.md",
            Self::Checklist => "checklist.md",
            Self::ReviewBrief => "brief.md",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Report => "report",
            Self::Checklist => "checklist",
            Self::ReviewBrief => "review-brief",
        }
    }
}

/// One archived file of a run.
#[derive(Serialize)]
struct ArchivedFile {
    issue_id: IssueId,
    run_id: String,
    attempt: i64,
    kind: ArchiveKind,
    /// Absolute, with forward slashes.
    path: String,
    /// When the file was last written.
    time: String,
    #[serde(skip)]
    written: std::time::SystemTime,
}

/// The `kind` file of `run`, if it was archived.
fn archived(ctx: &Ctx, run: &Run, kind: ArchiveKind) -> Option<ArchivedFile> {
    let path = ctx
        .root
        .join(FACTORY_DIR)
        .join(RUNS_DIR)
        .join(&run.id)
        .join(kind.file_name());
    let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file())?;
    let written = meta.modified().ok()?;
    let time = OffsetDateTime::from(written)
        .replace_nanosecond(0)
        .ok()?
        .format(&Rfc3339)
        .ok()?;
    Some(ArchivedFile {
        issue_id: run.issue_id.clone(),
        run_id: run.id.clone(),
        attempt: run.attempt,
        kind,
        path: worker::fwd(&path),
        time,
        written,
    })
}

fn require_issue(ctx: &Ctx, id: &IssueId) -> Result<(), AppError> {
    match ctx.store.get_issue(id)? {
        Some(_) => Ok(()),
        None => Err(AppError::not_found(format!("issue {id}"))),
    }
}

/// `klobuk run report <id>`: the worker's report of the newest attempt that has one.
fn report(ctx: &Ctx, id: &IssueId, attempt: Option<i64>, path_only: bool) -> Result<Rendered, AppError> {
    #[derive(Serialize)]
    struct ReportView {
        #[serde(flatten)]
        file: ArchivedFile,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    }
    require_issue(ctx, id)?;
    let file = ctx
        .store
        .runs(Some(id), false)?
        .iter()
        .filter(|r| attempt.is_none_or(|n| r.attempt == n))
        .filter_map(|r| archived(ctx, r, ArchiveKind::Report))
        .max_by_key(|f| f.attempt)
        .ok_or_else(|| {
            AppError::not_found(match attempt {
                Some(n) => format!(
                    "no archived report for attempt {n} of {id}; `klobuk run report {id} --list` shows \
                     what is archived"
                ),
                None => format!("no archived report for {id}"),
            })
        })?;
    let text = if path_only {
        None
    } else {
        let bytes =
            std::fs::read(&file.path).map_err(|e| AppError::io(format!("cannot read {}: {e}", file.path)))?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    };
    // a worker wrote it: the terminal shows it and never obeys it. `--json` and `--path` keep it as it is.
    // The printer ends the output with a newline of its own.
    let shown = match &text {
        Some(t) => visible_document(t.strip_suffix('\n').unwrap_or(t).trim_end_matches('\r')),
        None => file.path.clone(),
    };
    Rendered::new(&ReportView { file, text }, shown)
}

/// `klobuk run report <id> --list`: the files of the issue's runs and of its reviewers' runs.
fn list_archive(ctx: &Ctx, id: &IssueId) -> Result<Rendered, AppError> {
    require_issue(ctx, id)?;
    let mut issues = vec![id.clone()];
    issues.extend(super::merge::review_children(ctx, id)?);
    let mut files = Vec::new();
    for issue in &issues {
        for run in ctx.store.runs(Some(issue), false)? {
            files.extend(ArchiveKind::ALL.iter().filter_map(|k| archived(ctx, &run, *k)));
        }
    }
    files.sort_by_key(|f| (f.written, f.attempt));
    let text = if files.is_empty() {
        format!("nothing archived for {id}")
    } else {
        files
            .iter()
            .map(|f| {
                format!(
                    "{}  {:<10} attempt {:<3} {:<12} {}",
                    f.time,
                    f.issue_id,
                    f.attempt,
                    f.kind.label(),
                    f.path
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    Rendered::new(&files, text)
}

/// `klobuk run permit`: every waiting request with its whole input.
fn list_permissions(ctx: &Ctx) -> Result<Rendered, AppError> {
    let waiting = ctx.store.pending_permissions()?;
    let text = if waiting.is_empty() {
        "no permission request waits".to_string()
    } else {
        waiting
            .iter()
            .map(|p| {
                format!(
                    "#{} {} {} (asked {})\n    {}",
                    p.id,
                    p.issue_id,
                    visible_controls(&p.tool),
                    p.asked_at,
                    permission_lines(&p.input).join("\n    ")
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    Rendered::new(&waiting, text)
}

/// Whether the current directory is inside the repository and outside its worktrees directory, both
/// resolved on disk. A directory that cannot be resolved is a no.
pub(super) fn in_the_owners_place(ctx: &Ctx) -> bool {
    let real = |p: &std::path::Path| std::fs::canonicalize(p).ok();
    let worktrees = ctx.root.join(&ctx.config.repo.worktrees_dir);
    let cwd = std::env::current_dir().ok().and_then(|d| real(&d));
    match (cwd, real(&ctx.root), real(&worktrees)) {
        (Some(cwd), Some(root), Some(worktrees)) => cwd.starts_with(root) && !cwd.starts_with(worktrees),
        _ => false,
    }
}

/// `klobuk run permit <nr> once|run|deny`. Like every `run` command it is refused inside a worker run;
/// it is taken only from the repository outside its worktrees, so a session that only dropped its
/// variables does not answer its own request. This is not proof against a worker that also moves to the
/// repository root: the deny rules of its settings and its permission prompt stand before that.
fn permit(
    ctx: &Ctx,
    id: i64,
    answer: Option<PermitAnswer>,
    reason: Option<&str>,
) -> Result<Rendered, AppError> {
    if !matches!(ctx.lane.as_str(), LANE_HUMAN | LANE_ORCHESTRATOR) || !in_the_owners_place(ctx) {
        return Err(AppError::forbidden(format!(
            "a permission request is the owner's to answer, from the repository and outside its \
             worktrees directory; this call is elsewhere or speaks as `{}`",
            ctx.lane
        )));
    }
    let answer = match (answer, reason.map(str::trim).filter(|r| !r.is_empty())) {
        (Some(PermitAnswer::Once), None) => PermissionAnswer::Once,
        (Some(PermitAnswer::Run), None) => PermissionAnswer::ForRun,
        (Some(PermitAnswer::Deny), Some(why)) => PermissionAnswer::Deny(why.to_string()),
        (Some(PermitAnswer::Deny), None) => {
            return Err(AppError::usage(
                "deny needs the reason the worker receives: klobuk run permit <nr> deny \"<reason>\"",
            ))
        }
        _ => return Err(AppError::usage("only deny takes a reason")),
    };
    let p = ctx.store.answer_permission(id, &answer, &ctx.author())?;
    let what = match p.state {
        PermissionState::AllowedRun => "allowed for the rest of the run",
        PermissionState::Denied => "denied",
        _ => "allowed once",
    };
    let text = format!("{}: {} — {what}", p.issue_id, permission_summary(&p));
    Rendered::new(&p, text)
}

/// What `klobuk run budget` did to the latest run of an issue.
#[derive(Serialize)]
pub struct BudgetRaised {
    pub issue_id: IssueId,
    pub run_id: String,
    /// `None` when the run had no budget.
    pub old: Option<f64>,
    pub new: f64,
    pub cost_usd: f64,
    pub state_before: RunState,
    pub state: RunState,
}

impl BudgetRaised {
    pub fn text(&self) -> String {
        let usd = |v: f64| format!("${v:.2}");
        let moved = if self.state_before != self.state {
            format!("; {} -> {}", self.state_before, self.state)
        } else if self.state == RunState::OverBudget {
            // only the tool-call cap can leave a run here after the raise: no budget fixes that
            "; still over_budget, the tool-call cap holds".to_string()
        } else {
            String::new()
        };
        format!(
            "{} budget {} -> {} (cost {}{moved})",
            self.issue_id,
            self.old.map_or_else(|| "none".to_string(), usd),
            usd(self.new),
            usd(self.cost_usd),
        )
    }
}

/// Sets the budget of the latest run of `id` (also for the TUI key). An `over_budget` run goes back to
/// `working`; a value below the run's cost is a usage error, because the hook would trip it again.
pub fn raise_budget(ctx: &Ctx, id: &IssueId, usd: f64) -> Result<BudgetRaised, AppError> {
    if !usd.is_finite() || usd < 0.0 {
        return Err(AppError::usage(format!(
            "budget must be a number of USD >= 0, got {usd}"
        )));
    }
    let run = ctx
        .store
        .runs(Some(id), false)?
        .pop()
        .ok_or_else(|| AppError::not_found(format!("no run for {id}")))?;
    if usd < run.cost_usd {
        return Err(AppError::usage(format!(
            "budget ${usd:.2} is below the ${:.2} {id} has already cost; use at least that",
            run.cost_usd
        )));
    }
    let cap = ctx.config.worker.max_tool_calls as i64;
    let (before, after) = ctx.store.raise_run_budget(&run.id, usd, cap, &ctx.author())?;
    Ok(BudgetRaised {
        issue_id: after.issue_id,
        run_id: after.id,
        old: before.budget_usd,
        new: usd,
        cost_usd: after.cost_usd,
        state_before: before.state,
        state: after.state,
    })
}

/// Active runs of the current store snapshot, workers apart from reviewers, the waiting ones named.
pub fn active_run_counts(ctx: &Ctx) -> Result<RunCounts, AppError> {
    let issues = ctx.store.list_issues(&IssueFilter::default())?;
    let runs = ctx.store.runs(None, true)?;
    let waiting = super::remind::waiting_runs(&ctx.store, &runs)?;
    Ok(scheduler::count_active_runs(&issues, &runs, &waiting))
}

/// The allocation plan for the current store snapshot (also used by `run start --approve`).
///
/// Claims decide scope conflicts; only worker runs at work use up `[scheduler] max_parallel`.
pub fn current_plan(ctx: &Ctx) -> Result<AllocationPlan, AppError> {
    scheduler::validate_scope(&ctx.config.scheduler.hotspots)
        .map_err(|e| AppError::validation(format!("scheduler.hotspots: {e}")))?;
    let issues = ctx.store.list_issues(&IssueFilter::default())?;
    let deps = ctx.store.deps()?;
    let claims = ctx.store.active_claims()?;
    let runs = ctx.store.runs(None, true)?;
    let tracked = git::tracked_files(&ctx.root)?;
    let waiting = super::remind::waiting_runs(&ctx.store, &runs)?;
    let counts = scheduler::count_active_runs(&issues, &runs, &waiting);
    let input = SchedulerInput {
        issues: &issues,
        deps: &deps,
        claims: &claims,
        tracked_files: &tracked,
        active_workers: counts.working(),
        waiting_workers: counts.waiting,
        max_parallel: ctx.config.scheduler.max_parallel,
        max_waiting: ctx.config.scheduler.max_waiting,
        hotspots: &ctx.config.scheduler.hotspots,
    };
    Ok(scheduler::plan(&input, &ctx.config.repo.worktrees_dir)?)
}

fn plan(ctx: &Ctx) -> Result<Rendered, AppError> {
    let plan = current_plan(ctx)?;
    let counts = active_run_counts(ctx)?;
    let view = PlanView {
        capacity: ctx.config.scheduler.max_parallel,
        running: counts.working(),
        waiting: counts.waiting,
        max_waiting: ctx.config.scheduler.max_waiting,
        review_capacity: ctx.config.review.max_parallel as usize,
        reviewers_running: counts.reviewers,
        plan,
    };

    // like the reviewers in the TUI header, the waiting workers are named only when there is one
    let waiting = if view.waiting > 0 {
        format!(", waiting for you {}/{}", view.waiting, view.max_waiting)
    } else {
        String::new()
    };
    let mut text = format!(
        "plan {} — workers {}/{} running{waiting}, reviewers {}/{} running\n",
        view.plan.inputs_hash, view.running, view.capacity, view.reviewers_running, view.review_capacity
    );
    if view.plan.slots.is_empty() {
        text.push_str("slots: none\n");
    } else {
        text.push_str("slots:\n");
        for s in &view.plan.slots {
            text.push_str(&format!(
                "  {:<10} P{} {:<24} {:<22} scope: {}\n",
                s.issue,
                s.priority,
                s.branch,
                s.worktree,
                if s.scope.is_empty() {
                    "(none)".to_string()
                } else {
                    s.scope.join(" ")
                }
            ));
        }
    }
    if !view.plan.deferred.is_empty() {
        text.push_str("deferred:\n");
        for d in &view.plan.deferred {
            let reason = serde_json::to_value(&d.reason)
                .ok()
                .and_then(|v| {
                    let r = v.get("reason")?.as_str()?.to_string();
                    let detail = v.get("detail").map(|x| x.to_string()).unwrap_or_default();
                    Some(if detail.is_empty() {
                        r
                    } else {
                        format!("{r} {detail}")
                    })
                })
                .unwrap_or_default();
            text.push_str(&format!("  {:<10} {reason}\n", d.issue));
        }
    }
    Rendered::new(&view, text.trim_end())
}
