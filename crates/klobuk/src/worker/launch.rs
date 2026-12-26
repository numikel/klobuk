//! Starting a session: a worker on its issue, a reviewer on a finished branch, and their brief files.

use super::startup::START_NOTE;
use super::*;

const TRUST_MARKERS: [&str; 2] = ["trust this folder", "Yes, I trust"];

/// How long `agent start` is retried while Herdr says the pane's shell is not ready yet (capped by
/// `start_timeout_ms`), and how often.
const PANE_BUSY_WAIT_MS: u64 = 15_000;

const PANE_BUSY_POLL_MS: u64 = 500;

#[derive(Serialize)]
pub struct StartResult {
    pub run: Run,
    pub workspace_id: String,
    pub pane_id: String,
    pub agent: AgentInfo,
    pub trusted: bool,
}

/// Everything `launch` needs beyond the run itself.
pub(super) struct Launch<'a> {
    pub(super) run: &'a Run,
    pub(super) wt_abs: &'a Path,
    pub(super) label: String,
    /// Claude Code's session display name (`--name`); the Herdr agent name stays the issue id.
    pub(super) session_name: String,
    pub(super) settings_path: PathBuf,
    pub(super) model: Option<String>,
    pub(super) kick: String,
    /// The Claude session to go on with; `None` starts a new one.
    pub(super) resume: Option<String>,
    /// A reviewer, not a worker. After a startup-detection timeout whose agent never came up, a worker
    /// starts once more in a fresh workspace; a reviewer keeps the single attempt, and when it fails the
    /// run and the review issue are closed (see `start_failed`), because the merge queue starts a fresh
    /// reviewer on its next tick.
    pub(super) reviewer: bool,
}

/// Adds `vars` to the `env` of the settings file at `path`. The file holds the rules and hooks of the
/// session: it is replaced whole or left as it was.
fn add_to_settings_env(path: &Path, vars: &[(String, String)]) -> std::io::Result<()> {
    let mut settings: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    for (name, value) in vars {
        settings["env"][name] = value.as_str().into();
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&settings)?)?;
    std::fs::rename(&tmp, path)
}

/// A runtime workspace whose agent is about to be started: the run (patched with the workspace, the
/// pane and a fresh Claude session id) and everything `start_agent` and the later calls need.
pub(super) struct Pane {
    run: Run,
    ws: WorkspaceRef,
    pub(super) start: StartAgent,
    pub(super) handle: AgentHandle,
}

/// Tools a reviewer may use (gate commands are appended): reading, the two read-only git views, `klobuk`,
/// and the session task list it ticks the criteria off in.
#[allow(dead_code)] // wired into the merge flow by asf-21
const REVIEW_TOOLS: [&str; 12] = [
    "Read",
    "Grep",
    "Glob",
    "Bash(git diff *)",
    "Bash(git log *)",
    "Bash(git show *)",
    "Bash(git status *)",
    "Bash(klobuk *)",
    "TaskCreate",
    "TaskUpdate",
    "TaskList",
    "TaskGet",
];

/// Denied outright, so `permission_mode = auto` can never approve an edit for a reviewer.
/// (`MultiEdit` is gone from Claude Code; a deny rule for a missing tool only prints a warning.)
#[allow(dead_code)] // wired into the merge flow by asf-21
const REVIEW_DENY: [&str; 3] = ["Edit", "Write", "NotebookEdit"];

/// Longest value passed to `claude --name`.
const SESSION_NAME_MAX: usize = 60;

/// Display name for a Claude Code session (`claude --name`): `prefix`, a hyphen and a slug of `title`.
/// The runtime types the arguments into a shell, so the result has no spaces, quotes or other
/// shell-special characters: the slug is lowercase ASCII letters and digits with single hyphens
/// (every other character, non-ASCII included, is a separator) and the whole value is at most
/// `SESSION_NAME_MAX` characters. A title without ASCII letters or digits yields just `prefix`.
pub(super) fn session_name(prefix: &str, title: &str) -> String {
    let mut slug = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    // The slug is ASCII, so cutting at a byte offset cannot split a character.
    slug.truncate(SESSION_NAME_MAX.saturating_sub(prefix.len() + 1));
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}-{slug}")
    }
}

/// Run `git` in `dir` and return trimmed stdout (for what `klobuk_vcs::GitCli` does not offer).
#[allow(dead_code)] // wired into the merge flow by asf-21
fn git_out(dir: &Path, args: &[&str]) -> Result<String, AppError> {
    let out = klobuk_core::otel::withhold_keys(&mut std::process::Command::new("git"))
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| AppError::io(format!("cannot run git: {e}")))?;
    if !out.status.success() {
        return Err(AppError::new(
            ErrorCode::Backend,
            format!(
                "git {} (in {}): {}",
                args.join(" "),
                dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The prompt that starts a worker or a reviewer on its brief.
pub(super) fn kickoff_text(id: &IssueId) -> String {
    format!("Start {id}: read {FACTORY_DIR}/{RUNS_DIR}/{id}/brief.md and follow it.")
}

/// The label of the workspace a session of `issue` is started in.
pub(super) fn workspace_label(issue: &Issue) -> String {
    format!("{} {}", issue.id, issue.title)
}

fn starting_elsewhere(id: &IssueId) -> AppError {
    AppError::conflict(format!("another process is starting {id}"))
}

pub fn start_json(s: &StartResult) -> serde_json::Value {
    json!({ "run": s.run, "workspace_id": s.workspace_id, "pane_id": s.pane_id, "agent": s.agent, "trusted": s.trusted })
}

impl<'a> Worker<'a> {
    fn write_brief_files(&self, issue: &Issue, run: &Run, wt_abs: &Path) -> Result<PathBuf, AppError> {
        let store = &self.ctx.store;
        let all_deps = store.deps()?;
        let mut deps: Vec<(Issue, Vec<Comment>)> = Vec::new();
        for d in all_deps.iter().filter(|d| d.issue_id == issue.id) {
            if let Some(dep) = store.get_issue(&d.depends_on)? {
                let handoffs: Vec<Comment> = store
                    .comments(&dep.id)?
                    .into_iter()
                    .filter(|c| {
                        c.kind == CommentType::Handoff
                            && (c.to_lane == issue.id.as_str() || c.to_lane == LANE_ALL)
                    })
                    .collect();
                deps.push((dep, handoffs));
            }
        }
        let mut blockers = Vec::new();
        for d in all_deps.iter().filter(|d| d.depends_on == issue.id) {
            if let Some(x) = store.get_issue(&d.issue_id)? {
                blockers.push(x);
            }
        }
        let comments = store.comments(&issue.id)?;
        let runs_dir = Self::runs_dir(wt_abs, &issue.id);
        std::fs::create_dir_all(&runs_dir)?;
        // settings.json keeps the full path (hooks must not depend on PATH); every text an agent reads and
        // may copy into a comment says `klobuk` when it can
        let klobuk_text = klobuk_cmd();
        let report_rel = format!("{FACTORY_DIR}/{RUNS_DIR}/{}/report.md", issue.id);
        let brief = render_brief(&BriefInput {
            issue,
            deps: deps.iter().map(|(d, h)| (d, h.iter().collect())).collect(),
            comments: &comments,
            blockers: blockers.iter().collect(),
            worktree: &run.worktree,
            branch: &run.branch,
            report_path: &report_rel,
            budget_usd: run.budget_usd.unwrap_or(0.0),
            klobuk_bin: &klobuk_text,
            self_test: self.ctx.config.worker.self_test,
            gates: &self.ctx.config.gates,
            commits: &self.ctx.config.commits,
        });
        std::fs::write(runs_dir.join("brief.md"), brief)?;
        let settings_path = self.write_settings(issue, wt_abs)?;
        let brief_rel = format!("{FACTORY_DIR}/{RUNS_DIR}/{}/brief.md", issue.id);
        std::fs::write(
            wt_abs.join("CLAUDE.local.md"),
            render_claude_local(&issue.id, &brief_rel, &klobuk_text),
        )?;
        Ok(settings_path)
    }

    /// The settings of a worker's session, rendered from the config anew for every launch: the file
    /// lies where the worker may write.
    pub(super) fn write_settings(&self, issue: &Issue, wt_abs: &Path) -> Result<PathBuf, AppError> {
        let runs_dir = Self::runs_dir(wt_abs, &issue.id);
        std::fs::create_dir_all(&runs_dir)?;
        let klobuk_bin = crate::ctx::klobuk_bin();
        let w = &self.ctx.config.worker;
        let mut settings = render_settings(&SettingsInput {
            klobuk_bin: &klobuk_bin,
            allowed_tools: &w.allowed_tools,
            deny: &w.deny,
            scope: &issue.file_scope,
            hook_timeout_s: HOOK_TIMEOUT_S,
            permission_wait_minutes: self.ctx.config.worker.permission_wait_minutes,
        });
        settings["statusLine"]["refreshInterval"] = STATUS_REFRESH_S.into();
        let settings_path = runs_dir.join("settings.json");
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&settings).map_err(|e| AppError::io(e.to_string()))?,
        )?;
        Ok(settings_path)
    }

    pub fn start(&self, id: &IssueId, approve: Option<&str>) -> Result<StartResult, AppError> {
        let store = &self.ctx.store;
        let issue = store
            .get_issue(id)?
            .ok_or_else(|| AppError::not_found(format!("issue {id}")))?;
        if let Some(hash) = approve {
            let current = crate::commands::run::current_plan(self.ctx)?.inputs_hash;
            if hash != current {
                return Err(AppError::conflict(format!(
                    "plan changed since approval (now {current}); re-run `klobuk run plan`"
                )));
            }
        }
        let worktree_rel = self.worktree_rel(id);
        let branch = format!("feat/{id}");
        let _starting = self.start_lock(id)?.ok_or_else(|| starting_elsewhere(id))?;
        store.claim(
            id,
            &NewClaim {
                worker: id.to_string(),
                run_id: None,
                worktree: Some(worktree_rel.clone()),
                branch: Some(branch.clone()),
                note: Some(START_NOTE.into()),
            },
        )?;
        let release = |e: AppError| -> AppError {
            let _ = store.release(id);
            e
        };
        self.rt.health().map_err(rt_err).map_err(release)?;

        let wt_abs = self.ctx.root.join(&worktree_rel);
        let created_wt = !wt_abs.exists();
        let base = self
            .vcs
            .worktree_add(
                &self.ctx.root,
                &wt_abs,
                &branch,
                &self.ctx.config.repo.default_branch,
            )
            .map_err(vcs_err)
            .map_err(release)?;
        let rollback = |e: AppError| -> AppError {
            if created_wt {
                let _ = self.vcs.worktree_remove(&self.ctx.root, &wt_abs);
            }
            let _ = store.release(id);
            e
        };
        let run = store
            .create_run(&NewRun {
                issue_id: id.clone(),
                runtime: self.ctx.config.worker.runtime.clone(),
                worktree: worktree_rel.clone(),
                branch: branch.clone(),
                base_sha: base,
                budget_usd: Some(self.ctx.config.worker.budget_usd),
            })
            .map_err(AppError::from)
            .map_err(rollback)?;
        store.set_claim_run(id, &run.id)?;
        let fail_run = |e: AppError| -> AppError {
            let _ = self.set_state(&run, RunState::Failed, Some(e.message.clone()));
            rollback(e)
        };
        let settings_path = self.write_brief_files(&issue, &run, &wt_abs).map_err(fail_run)?;
        self.launch(
            &Launch {
                run: &run,
                wt_abs: &wt_abs,
                label: workspace_label(&issue),
                session_name: session_name(id.as_str(), &issue.title),
                settings_path,
                model: self.ctx.config.worker.model.clone(),
                kick: kickoff_text(id),
                resume: None,
                reviewer: false,
            },
            &fail_run,
        )
    }

    /// Open the runtime workspace, start Claude with the prepared settings, send the kick-off prompt
    /// and mark the run `working`. Shared by workers and reviewers; `fail_run` undoes whatever the
    /// caller set up when a step before the agent exists fails.
    fn launch(
        &self,
        l: &Launch<'_>,
        fail_run: &dyn Fn(AppError) -> AppError,
    ) -> Result<StartResult, AppError> {
        let store = &self.ctx.store;
        let Pane {
            mut run,
            mut ws,
            mut start,
            mut handle,
        } = self.open_pane(l, l.run).map_err(fail_run)?;
        let give_up =
            |run: &Run, handle: &AgentHandle, e: RuntimeError| self.start_failed(l, run, handle, e, fail_run);
        let mut trusted = false;
        let _up = match self.start_agent_patiently(&start) {
            Ok(a) => a,
            Err(RuntimeError::NotReady(msg)) => {
                let screen = self.rt.read(&handle, 60).unwrap_or_default();
                let is_trust = TRUST_MARKERS
                    .iter()
                    .any(|m| screen.to_lowercase().contains(&m.to_lowercase()));
                if is_trust && self.ctx.config.worker.auto_trust {
                    self.rt.send_keys(&handle, &["down", "enter"]).map_err(rt_err)?;
                    trusted = true;
                    match self.rt.wait(
                        &handle,
                        &[AgentState::Idle],
                        self.ctx.config.worker.start_timeout_ms,
                    ) {
                        Ok(a) => a,
                        Err(_) => self
                            .start_and_await(&start, &handle)
                            .map_err(|e| give_up(&run, &handle, e))?,
                    }
                } else {
                    return Err(give_up(&run, &handle, RuntimeError::NotReady(msg)));
                }
            }
            Err(RuntimeError::Timeout(msg)) => match self.await_started(&handle, msg) {
                Ok(a) => a,
                Err(first) if !l.reviewer => {
                    // The pane never came up: record why, drop the dead workspace and try exactly once more
                    // in a fresh one (new pane, new session id). A second failure blocks as before.
                    store.append_event(&NewEvent {
                        kind: "run.start_retry".into(),
                        issue_id: Some(run.issue_id.clone()),
                        run_id: Some(run.id.clone()),
                        actor: Some(LANE_ORCHESTRATOR.into()),
                        payload: json!({ "reason": first.to_string(), "workspace_id": ws.workspace_id }),
                    })?;
                    close_recorded(self.ctx, &*self.rt, &run, &ws.workspace_id);
                    let pane = self.open_pane(l, &run).map_err(fail_run)?;
                    (run, ws, start, handle) = (pane.run, pane.ws, pane.start, pane.handle);
                    self.start_and_await(&start, &handle)
                        .map_err(|e| give_up(&run, &handle, e))?
                }
                Err(e) => return Err(give_up(&run, &handle, e)),
            },
            Err(e) => return Err(give_up(&run, &handle, e)),
        };
        let agent = self
            .send_kickoff(&run, &handle, &l.kick, "start")
            .map_err(|e| give_up(&run, &handle, e))?;
        let run = store.update_run(
            &run.id,
            &RunPatch {
                state: Some(RunState::Working),
                last_seen_at: Some(now_rfc3339()),
                herdr_revision: Some(agent.revision),
                claude_session_id: agent.session_id.clone().or(run.claude_session_id.clone()),
                ..RunPatch::default()
            },
        )?;
        Ok(StartResult {
            run,
            workspace_id: ws.workspace_id,
            pane_id: ws.pane_id,
            agent,
            trusted,
        })
    }

    /// Open a runtime workspace for `run` and prepare the `start_agent` call: record workspace, pane
    /// and a new Claude session id on the run, label the pane and build the `claude` arguments.
    /// A retry calls this again, so nothing from an abandoned launch (notably the session id) is reused.
    pub(super) fn open_pane(&self, l: &Launch<'_>, run: &Run) -> Result<Pane, AppError> {
        let id = &run.issue_id;
        let telemetry = self.session_telemetry(l, run);
        let mut env = vec![
            (ENV_ISSUE.into(), id.to_string()),
            (crate::commands::hook::ENV_RUN.into(), run.id.clone()),
        ];
        env.extend(telemetry.iter().cloned());
        // the pane takes its variables from the runtime's server, the settings win over them
        if telemetry.is_empty() {
            // the server may hold the key of the receiver; in the pane only, so that an `env` of the
            // owner's own Claude Code settings still applies
            env.extend(klobuk_core::otel::key_variables().map(|name| (name, String::new())));
        } else {
            if let Err(e) = add_to_settings_env(&l.settings_path, &telemetry) {
                telemetry::warn(&format!(
                    "klobuk: cannot add the telemetry to the settings of {id}: {e}"
                ));
            }
        }
        let ws = self
            .rt
            .open_workspace(&OpenWorkspace {
                cwd: l.wt_abs.to_path_buf(),
                label: l.label.clone(),
                env,
            })
            .map_err(rt_err)?;
        let (session_flag, session_id) = match &l.resume {
            Some(id) => ("--resume", id.clone()),
            None => ("--session-id", uuid::Uuid::new_v4().to_string()),
        };
        let run = self.ctx.store.update_run(
            &run.id,
            &RunPatch {
                workspace_id: Some(ws.workspace_id.clone()),
                pane_id: Some(ws.pane_id.clone()),
                agent_name: Some(id.to_string()),
                claude_session_id: Some(session_id.clone()),
                ..RunPatch::default()
            },
        )?;
        let _ = self.rt.report(
            &ws.pane_id,
            Some(id.as_str()),
            &[
                ("issue".into(), id.to_string()),
                (
                    "budget".into(),
                    format!(
                        "{:.2}",
                        run.budget_usd.unwrap_or(self.ctx.config.worker.budget_usd)
                    ),
                ),
            ],
        );
        let mut args = vec![
            "--permission-mode".to_string(),
            self.ctx.config.worker.permission_mode.clone(),
            "--settings".to_string(),
            fwd(&l.settings_path),
            session_flag.to_string(),
            session_id,
            "--name".to_string(),
            l.session_name.clone(),
        ];
        if self.ctx.config.worker.remote_control {
            args.push("--remote-control".into());
            args.push(l.session_name.clone());
        }
        if let Some(m) = &l.model {
            args.push("--model".into());
            args.push(m.clone());
        }
        let start = StartAgent {
            name: id.to_string(),
            pane_id: ws.pane_id.clone(),
            args,
            timeout_ms: self.ctx.config.worker.start_timeout_ms,
        };
        let handle = AgentHandle {
            name: id.to_string(),
            pane_id: ws.pane_id.clone(),
            workspace_id: ws.workspace_id.clone(),
        };
        Ok(Pane {
            run,
            ws,
            start,
            handle,
        })
    }

    /// The variables that turn on Claude Code's telemetry in this session; none unless `[telemetry]`
    /// has both `enabled` and `workers`.
    fn session_telemetry(&self, l: &Launch<'_>, run: &Run) -> Vec<(String, String)> {
        let cfg = &self.ctx.config.telemetry;
        if !(cfg.enabled && cfg.workers) {
            return Vec::new();
        }
        let mut issue = run.issue_id.clone();
        if l.reviewer {
            // a store that cannot be read costs the session this join, never its start
            if let Some(reviewed) = self
                .ctx
                .store
                .get_issue(&issue)
                .ok()
                .flatten()
                .and_then(|i| i.parent_id)
            {
                issue = reviewed;
            }
        }
        let session = sessions::Session {
            issue: issue.as_str(),
            run: &run.id,
            attempt: run.attempt,
            role: if l.reviewer { "reviewer" } else { "worker" },
            root: &self.ctx.root,
        };
        sessions::environment(&process_env, &session)
    }

    /// `start_agent`, and when Herdr's startup detection times out, a re-read of the agent instead of
    /// a verdict: it may be up and ready (`await_started`).
    pub(super) fn start_and_await(
        &self,
        start: &StartAgent,
        handle: &AgentHandle,
    ) -> Result<AgentInfo, RuntimeError> {
        match self.start_agent_patiently(start) {
            Err(RuntimeError::Timeout(msg)) => self.await_started(handle, msg),
            other => other,
        }
    }

    /// `start_agent`, polled while Herdr refuses it because the shell of the fresh pane is not ready
    /// yet (`agent_pane_busy`, seen under load right after `workspace create`). The polling lasts at
    /// most `PANE_BUSY_WAIT_MS` and never longer than `start_timeout_ms`; any other outcome, or a pane
    /// that is still busy at the end, is returned as it came.
    fn start_agent_patiently(&self, start: &StartAgent) -> Result<AgentInfo, RuntimeError> {
        let budget = self.ctx.config.worker.start_timeout_ms.min(PANE_BUSY_WAIT_MS);
        let deadline = std::time::Instant::now() + Duration::from_millis(budget);
        loop {
            match self.rt.start_agent(start) {
                Err(e) if klobuk_runtime::herdr::is_pane_busy(&e) => {
                    let left = deadline.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        return Err(e);
                    }
                    std::thread::sleep(left.min(Duration::from_millis(PANE_BUSY_POLL_MS)));
                }
                other => return other,
            }
        }
    }

    /// `start_agent` timed out: Herdr's startup detection gave up, but the agent may still be coming
    /// up. Re-read its state for up to `start_timeout_ms` and accept `idle`, `done` or `working`
    /// (it is up). Anything else (`unknown`, `blocked`) ends in a timeout error that names the last
    /// state seen, which becomes the reason of a retry or of the BLOCKER.
    fn await_started(&self, handle: &AgentHandle, msg: String) -> Result<AgentInfo, RuntimeError> {
        let deadline =
            std::time::Instant::now() + Duration::from_millis(self.ctx.config.worker.start_timeout_ms);
        let mut last = AgentState::Unknown;
        loop {
            if let Ok(info) = self.rt.info(handle) {
                if matches!(
                    info.state,
                    AgentState::Idle | AgentState::Done | AgentState::Working
                ) {
                    return Ok(info);
                }
                last = info.state;
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(RuntimeError::Timeout(format!(
                    "{msg}; agent state after re-read: {last}"
                )));
            }
            std::thread::sleep(left.min(Duration::from_millis(2000)));
        }
    }

    /// The review child of `issue`: reuse the open one, else create it `ready` (the claim moves it to
    /// `in-progress`). It carries the worker's file scope so the scheduler sees the same footprint.
    #[allow(dead_code)] // wired into the merge flow by asf-21
    fn review_issue(&self, issue: &Issue) -> Result<Issue, AppError> {
        let title = format!("Review {}: {}", issue.id, issue.title);
        let store = &self.ctx.store;
        let open = store
            .list_issues(&IssueFilter {
                kind: Some(IssueType::Review),
                parent: Some(issue.id.clone()),
                ..IssueFilter::default()
            })?
            .into_iter()
            .rfind(|i| i.title == title && !i.status.is_terminal());
        // the list the reviewer is given, without what earlier rounds settled
        let acceptance: Vec<Acceptance> = issue
            .acceptance
            .iter()
            .map(|a| Acceptance {
                tick: None,
                ..a.clone()
            })
            .collect();
        if let Some(i) = open {
            if i.acceptance == acceptance {
                return Ok(i);
            }
            // the brief is rendered again from the issue as it is now
            return Ok(store.update_issue(
                &i.id,
                &IssuePatch {
                    acceptance: Some(acceptance),
                    ..IssuePatch::default()
                },
            )?);
        }
        Ok(store.create_issue(&NewIssue {
            title,
            body: format!(
                "Read-only review of {} on branch feat/{}. The verdict is the DECISION comment the reviewer posts on {}.",
                issue.id, issue.id, issue.id
            ),
            kind: IssueType::Review,
            status: Status::Ready,
            priority: issue.priority,
            parent_id: Some(issue.id.clone()),
            file_scope: issue.file_scope.clone(),
            acceptance,
            ..NewIssue::default()
        })?)
    }

    /// A worktree at `sha` with a detached HEAD, so the branch itself stays checked out where it is
    /// (git refuses to check one branch out twice). An existing one is moved to `sha`.
    #[allow(dead_code)] // wired into the merge flow by asf-21
    fn detached_worktree(&self, wt_abs: &Path, sha: &str) -> Result<(), AppError> {
        if wt_abs.exists() {
            if !wt_abs.join(".git").exists() {
                return Err(AppError::conflict(format!(
                    "{} already exists and is not a worktree",
                    wt_abs.display()
                )));
            }
            if git_out(wt_abs, &["rev-parse", "HEAD"])? != sha {
                git_out(wt_abs, &["checkout", "--detach", sha])?;
            }
            return Ok(());
        }
        if let Some(parent) = wt_abs.parent() {
            std::fs::create_dir_all(parent)?;
        }
        git_out(
            &self.ctx.root,
            &["worktree", "add", "--detach", &fwd(wt_abs), sha],
        )?;
        Ok(())
    }

    /// Brief, settings and `CLAUDE.local.md` of a reviewer. Edit and Write are neither allowed nor
    /// reachable: they are denied outright, and the `Stop` hook is dropped because it would push a
    /// reviewer (who never runs `issue finish`) through the worker's finish ritual.
    #[allow(dead_code)] // wired into the merge flow by asf-21
    fn write_review_files(
        &self,
        issue: &Issue,
        run: &Run,
        review: &Run,
        wt_abs: &Path,
    ) -> Result<PathBuf, AppError> {
        // the newest merge item says what the queue did: what it rebased the branch onto (the run's
        // start is stale after that) and which gates have a result on that commit
        let item = self
            .ctx
            .store
            .merge_queue()?
            .into_iter()
            .rfind(|m| m.issue_id == issue.id);
        // the same rule as the Queue view: the event names the attempt it belongs to
        let gates_reused = match &item {
            Some(m) => match &m.run_id {
                Some(run_id) => self
                    .ctx
                    .store
                    .last_run_event(run_id, GATES_REUSED)?
                    .is_some_and(|e| e.payload["merge_id"] == m.id && e.payload["attempt"] == m.attempts),
                None => false,
            },
            None => false,
        };
        let base_sha = item
            .as_ref()
            .and_then(|m| m.rebased_onto.clone())
            .unwrap_or_else(|| run.base_sha.clone());
        let results = item.map_or_else(Vec::new, |m| m.gate_results);
        let ran: Vec<String> = results
            .iter()
            .filter(|r| r.skipped.is_none())
            .filter_map(|r| self.ctx.config.gates.iter().find(|g| g.name == r.name))
            .map(|g| g.cmd.join(" "))
            .collect();
        let skipped: Vec<(String, String)> = results
            .iter()
            .filter_map(|r| Some((r.name.clone(), r.skipped.clone()?)))
            .collect();
        let runs_dir = Self::runs_dir(wt_abs, &review.issue_id);
        std::fs::create_dir_all(&runs_dir)?;
        let brief = klobuk_core::brief::render_review_brief(&klobuk_core::brief::ReviewInput {
            issue,
            comments: &self.ctx.store.comments(&issue.id)?,
            gates_reused,
            base_sha: &base_sha,
            worktree: &review.worktree,
            branch: &run.branch,
            gates: &ran,
            klobuk_bin: &klobuk_cmd(),
            commits: &self.ctx.config.commits,
            configured: &self.ctx.config.gates,
            skipped: &skipped,
        });
        std::fs::write(runs_dir.join("brief.md"), &brief)?;
        // the review worktree is removed after the merge and takes its copy along: keep one next to the
        // reports, under the review run's id, the way `archive_report` does for the worker's report
        let kept = self.ctx.root.join(FACTORY_DIR).join(RUNS_DIR).join(&review.id);
        std::fs::create_dir_all(&kept)?;
        std::fs::write(kept.join("brief.md"), &brief)?;

        let settings_path = self.write_review_settings(&review.issue_id, wt_abs)?;
        let brief_rel = format!("{FACTORY_DIR}/{RUNS_DIR}/{}/brief.md", review.issue_id);
        std::fs::write(
            wt_abs.join("CLAUDE.local.md"),
            klobuk_core::brief::render_reviewer_local(&review.issue_id, &issue.id, &brief_rel),
        )?;
        Ok(settings_path)
    }

    /// The read-only settings of a reviewer's session (see [`Worker::write_settings`]).
    pub(super) fn write_review_settings(&self, rid: &IssueId, wt_abs: &Path) -> Result<PathBuf, AppError> {
        let klobuk_bin = crate::ctx::klobuk_bin();
        let runs_dir = Self::runs_dir(wt_abs, rid);
        std::fs::create_dir_all(&runs_dir)?;
        let mut allowed: Vec<String> = REVIEW_TOOLS.iter().map(|t| t.to_string()).collect();
        // every configured gate stays allowed, also one that only another stage runs
        allowed.extend(
            self.ctx
                .config
                .gates
                .iter()
                .map(|g| format!("Bash({})", g.cmd.join(" "))),
        );
        let mut deny = self.ctx.config.worker.deny.clone();
        for t in REVIEW_DENY {
            if !deny.iter().any(|d| d == t) {
                deny.push(t.to_string());
            }
        }
        let mut settings = render_settings(&SettingsInput {
            klobuk_bin: &klobuk_bin,
            allowed_tools: &allowed,
            deny: &deny,
            scope: &[],
            hook_timeout_s: HOOK_TIMEOUT_S,
            permission_wait_minutes: self.ctx.config.worker.permission_wait_minutes,
        });
        if let Some(hooks) = settings.get_mut("hooks").and_then(|h| h.as_object_mut()) {
            hooks.remove("Stop");
        }
        settings["statusLine"]["refreshInterval"] = STATUS_REFRESH_S.into();
        // newer models get the task tools only when the session opts in; an allow rule does not
        settings["env"] = serde_json::json!({
            "CLAUDE_CODE_ENABLE_TODO_TOOLS": "1",
            "CLAUDE_CODE_ENABLE_TASKS": "1",
        });
        let settings_path = runs_dir.join("settings.json");
        std::fs::write(
            &settings_path,
            serde_json::to_string_pretty(&settings).map_err(|e| AppError::io(e.to_string()))?,
        )?;
        Ok(settings_path)
    }

    /// Start the read-only reviewer for `issue`, whose worker ran as `run`: a child `review` issue
    /// (`Review <id>: <title>`, same file scope, `in-progress`), a detached worktree at
    /// `.worktrees/<review-id>` on the branch tip, and Claude on `[review] model` with read-only tools.
    ///
    /// Idempotent: the review issue and its worktree are reused, and a review run that is still
    /// active is returned as it is instead of starting a second agent. The review issue's id is the
    /// reviewer's lane, so its comments are authored `agent:<review-id>`.
    #[allow(dead_code)] // wired into the merge flow by asf-21
    pub fn start_review(&self, issue: &Issue, run: &Run) -> Result<StartResult, AppError> {
        let store = &self.ctx.store;
        let review = self.review_issue(issue)?;
        let rid = review.id.clone();

        if let Some(active) = store.runs(Some(&rid), true)?.into_iter().last() {
            let agent = self.rt.info(&Self::handle(&active)?).map_err(rt_err)?;
            return Ok(StartResult {
                workspace_id: active.workspace_id.clone().unwrap_or_default(),
                pane_id: active.pane_id.clone().unwrap_or_default(),
                run: active,
                agent,
                trusted: false,
            });
        }

        let sha = git_out(
            &self.ctx.root,
            &["rev-parse", "--verify", &format!("refs/heads/{}", run.branch)],
        )?;
        let wt_rel = self.worktree_rel(&rid);
        let wt_abs = self.ctx.root.join(&wt_rel);
        self.detached_worktree(&wt_abs, &sha)?;

        let _starting = self.start_lock(&rid)?.ok_or_else(|| starting_elsewhere(&rid))?;
        // A claim left over from a crashed review is dropped; the claim itself moves the issue to in-progress.
        if store.active_claims()?.iter().any(|c| c.issue_id == rid) {
            store.release(&rid)?;
        }
        if store.get_issue(&rid)?.map(|i| i.status) != Some(Status::Ready) {
            store.set_status(&rid, Status::Ready, LANE_ORCHESTRATOR)?;
        }
        store.claim(
            &rid,
            &NewClaim {
                worker: rid.to_string(),
                run_id: None,
                worktree: Some(wt_rel.clone()),
                branch: Some(run.branch.clone()),
                note: Some("klobuk review".into()),
            },
        )?;
        let release = |e: AppError| -> AppError {
            let _ = store.release(&rid);
            e
        };
        self.rt.health().map_err(rt_err).map_err(release)?;
        let rrun = store
            .create_run(&NewRun {
                issue_id: rid.clone(),
                runtime: self.ctx.config.worker.runtime.clone(),
                worktree: wt_rel,
                branch: run.branch.clone(),
                base_sha: run.base_sha.clone(),
                budget_usd: Some(self.ctx.config.worker.budget_usd),
            })
            .map_err(AppError::from)
            .map_err(release)?;
        store.set_claim_run(&rid, &rrun.id)?;
        let fail_run = |e: AppError| -> AppError {
            let _ = self.set_state(&rrun, RunState::Failed, Some(e.message.clone()));
            release(e)
        };
        let settings_path = self
            .write_review_files(issue, run, &rrun, &wt_abs)
            .map_err(fail_run)?;
        self.launch(
            &Launch {
                run: &rrun,
                wt_abs: &wt_abs,
                label: workspace_label(&review),
                session_name: session_name(&format!("review-{}", issue.id), &issue.title),
                settings_path,
                model: Some(self.ctx.config.review.model.clone()),
                kick: kickoff_text(&rid),
                resume: None,
                reviewer: true,
            },
            &fail_run,
        )
    }

    /// Startup of `l`'s agent failed for good. A worker is blocked (`block_start`). A reviewer is not
    /// worth a human's attention yet: its workspace is closed, its run `failed`, its claim released and
    /// its review issue `cancelled`, so no slot stays taken and no BLOCKER is posted; the merge queue
    /// decides whether to start a fresh reviewer.
    fn start_failed(
        &self,
        l: &Launch<'_>,
        run: &Run,
        handle: &AgentHandle,
        e: RuntimeError,
        fail_run: &dyn Fn(AppError) -> AppError,
    ) -> AppError {
        if !l.reviewer {
            return self.block_start(run, handle, e);
        }
        close_recorded(self.ctx, &*self.rt, run, &handle.workspace_id);
        let err = fail_run(AppError::new(
            ErrorCode::Blocked,
            format!("reviewer {} could not start: {e}", run.issue_id),
        ));
        let _ = self
            .ctx
            .store
            .set_status(&run.issue_id, Status::Cancelled, LANE_ORCHESTRATOR);
        err
    }

    /// Startup could not reach a working agent: keep the claim and workspace for inspection, tell the human.
    fn block_start(&self, run: &Run, handle: &AgentHandle, e: RuntimeError) -> AppError {
        // the history of a `working` agent may be refused: its screen is still to be had
        let screen = self
            .rt
            .read(handle, 40)
            .or_else(|_| self.rt.read_visible(handle))
            .unwrap_or_default();
        let _ = self.set_state(run, RunState::Blocked, Some(e.to_string()));
        let _ = self.blocker(
            run,
            format!(
                "Worker for {} could not start: {e}\n\nScreen:\n```\n{}\n```\nInspect the pane (`klobuk run show {}`), answer with \
                 `klobuk run keys {} <key>` / `klobuk run reply {} <text>`, or `klobuk run abort {}`.",
                run.issue_id,
                tail(&screen, BLOCKER_SCREEN_LINES),
                run.issue_id,
                run.issue_id,
                run.issue_id,
                run.issue_id
            ),
        );
        AppError::new(
            ErrorCode::Blocked,
            format!("worker for {} is blocked at startup: {e}", run.issue_id),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::tests::*;
    use klobuk_runtime::FakeRuntime;
    use std::process::Command;

    #[test]
    fn a_reviewer_whose_prompt_never_leaves_the_input_counts_as_not_started() {
        let mut fx = fixture();
        fx.ctx.config.worker.start_timeout_ms = 200;
        FakeRuntime::new(fake_path(&fx))
            .script(json!({ "prompt": [{"unsent": true, "swallow_enter": 99}] }))
            .unwrap();

        let err = worker(&fx)
            .start_review(&fx.issue, &fx.run)
            .err()
            .expect("no start");

        assert!(err.message.contains("still in the input"), "{}", err.message);
        let review = &reviews(&fx)[0];
        assert_eq!(review.status, Status::Cancelled);
        let runs = fx.ctx.store.runs(Some(&review.id), false).unwrap();
        assert_eq!(runs.last().unwrap().state, RunState::Failed);
        let log = FakeRuntime::new(fake_path(&fx)).log();
        assert_eq!(log.iter().filter(|e| e.op == "send_keys").count(), 1);
        assert!(log.iter().any(|e| e.op == "close_workspace"));
    }

    fn reviews(fx: &Fx) -> Vec<Issue> {
        fx.ctx
            .store
            .list_issues(&IssueFilter {
                kind: Some(IssueType::Review),
                ..IssueFilter::default()
            })
            .unwrap()
    }

    #[test]
    fn session_name_is_the_prefix_and_a_slug_of_the_title() {
        assert_eq!(
            session_name("asf-27", "Add klobuk issue scope add/rm and scope request"),
            "asf-27-add-klobuk-issue-scope-add-rm-and-scope-request"
        );
        assert_eq!(
            session_name("review-asf-1", "Add Greeting"),
            "review-asf-1-add-greeting"
        );
    }

    #[test]
    fn session_name_treats_non_ascii_as_a_separator() {
        assert_eq!(session_name("asf-1", "Zażółć gęślą jaźń 2"), "asf-1-za-g-l-ja-2");
    }

    #[test]
    fn session_name_collapses_runs_of_punctuation_and_trims_the_ends() {
        assert_eq!(
            session_name("asf-1", "  --Fix `foo::bar()`!! (really) -- "),
            "asf-1-fix-foo-bar-really"
        );
    }

    #[test]
    fn session_name_is_just_the_prefix_without_ascii_alphanumerics() {
        for title in ["", "!!! --- ???", "日本語のタイトル", "  \t "] {
            assert_eq!(session_name("asf-1", title), "asf-1", "{title:?}");
        }
    }

    #[test]
    fn session_name_is_at_most_60_characters_and_never_ends_in_a_hyphen() {
        let long = "word ".repeat(40);
        let n = session_name("asf-123", &long);
        assert!(n.len() <= 60, "{n}");
        assert!(n.starts_with("asf-123-word-word"), "{n}");
        assert!(!n.ends_with('-'), "{n}");

        // The cut lands exactly on a hyphen: 5 + 1 + 53 letters fill 59, the 60th character is '-'.
        let n = session_name("asf-1", &format!("{} b", "a".repeat(53)));
        assert_eq!(n, format!("asf-1-{}", "a".repeat(53)));

        // A cut inside a word keeps the letters before it.
        let n = session_name("asf-1", &"a".repeat(100));
        assert_eq!(n.len(), 60);
        assert_eq!(n, format!("asf-1-{}", "a".repeat(54)));
    }

    #[test]
    fn session_name_has_only_lowercase_ascii_letters_digits_and_hyphens() {
        let n = session_name("asf-9", "He said \"hi\" & it's $HOME; rm -rf / ĄĘ 42");
        assert!(
            n.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "{n}"
        );
        assert!(!n.contains("--"), "{n}");
    }

    #[test]
    fn start_review_twice_reuses_the_review_issue_and_its_detached_worktree() {
        let fx = fixture();
        let root = fx.dir.path();
        let w = worker(&fx);
        let tip = git(root, &["rev-parse", "feat/asf-1"]);
        // queued and gated, but without a rebase on record
        let item = fx
            .ctx
            .store
            .enqueue_merge(&fx.issue.id, Some(&fx.run.id), "feat/asf-1")
            .unwrap();
        fx.ctx
            .store
            .update_merge(
                item.id,
                &MergePatch {
                    gate_results: Some(vec![klobuk_core::vcs::GateResult {
                        name: "fmt".into(),
                        ok: true,
                        exit_code: Some(0),
                        duration_ms: 1,
                        tail: String::new(),
                        attempts: 1,
                        skipped: None,
                    }]),
                    ..MergePatch::default()
                },
            )
            .unwrap();

        let say = |kind: CommentType, author: &str, to: &str, body: &str, reply_to: Option<i64>| {
            fx.ctx
                .store
                .add_comment(&NewComment {
                    issue_id: fx.issue.id.clone(),
                    author: author.into(),
                    kind,
                    to_lane: to.into(),
                    body: body.into(),
                    reply_to,
                })
                .unwrap()
        };
        let asked = say(
            CommentType::Question,
            "agent:asf-1",
            "human",
            "Which drink?",
            None,
        );
        say(CommentType::Answer, "human", "asf-1", "coffee", Some(asked.id));

        let first = w.start_review(&fx.issue, &fx.run).unwrap();
        let review = first.run.issue_id.clone();
        assert_eq!(first.run.state, RunState::Working);

        let rs = reviews(&fx);
        assert_eq!(rs.len(), 1);
        let r = &rs[0];
        assert_eq!(r.id, review);
        assert_eq!(r.title, "Review asf-1: add greeting");
        assert_eq!(r.parent_id.as_ref(), Some(&fx.issue.id));
        assert_eq!(r.file_scope, fx.issue.file_scope);
        assert_eq!(r.status, Status::InProgress);

        // detached worktree at the branch tip; the branch stays checked out in its own worktree
        let wt = root.join(".worktrees").join(review.as_str());
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]), tip);
        assert!(
            Command::new("git")
                .args(["symbolic-ref", "-q", "HEAD"])
                .current_dir(&wt)
                .status()
                .unwrap()
                .code()
                != Some(0),
            "HEAD must be detached"
        );
        assert_eq!(
            git(
                &root.join(".worktrees").join("asf-1"),
                &["rev-parse", "--abbrev-ref", "HEAD"]
            ),
            "feat/asf-1"
        );

        // brief, read-only settings and the model for the reviewer
        let runs_dir = wt.join(FACTORY_DIR).join(RUNS_DIR).join(review.as_str());
        let brief = std::fs::read_to_string(runs_dir.join("brief.md")).unwrap();
        assert!(
            brief.contains("# Review asf-1: add greeting") && brief.contains("cargo fmt --check"),
            "{brief}"
        );
        assert!(
            brief.contains(&format!("base_sha: `{}`", fx.run.base_sha)),
            "without a rebase the reviewer diffs against the worker's start:\n{brief}"
        );
        assert!(
            brief.contains("## Decisions of the owner") && brief.contains("Which drink?"),
            "{brief}"
        );
        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(runs_dir.join("settings.json")).unwrap()).unwrap();
        let strs = |k: &str| -> Vec<String> {
            settings["permissions"][k]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        let allow = strs("allow");
        for t in [
            "Read",
            "Grep",
            "Glob",
            "Bash(git diff *)",
            "Bash(git log *)",
            "Bash(git show *)",
            "Bash(git status *)",
            "Bash(klobuk *)",
            "Bash(cargo fmt --check)",
            "TaskCreate",
            "TaskUpdate",
            "TaskList",
            "TaskGet",
        ] {
            assert!(allow.iter().any(|a| a == t), "{t} missing in {allow:?}");
        }
        // newer models have no task tools unless the session opts in
        assert_eq!(
            settings["env"],
            serde_json::json!({ "CLAUDE_CODE_ENABLE_TODO_TOOLS": "1", "CLAUDE_CODE_ENABLE_TASKS": "1" })
        );
        assert!(
            !allow
                .iter()
                .any(|a| a.starts_with("Edit") || a.starts_with("Write")),
            "{allow:?}"
        );
        let deny = strs("deny");
        for t in ["Edit", "Write", "NotebookEdit"] {
            assert!(deny.iter().any(|d| d == t), "{t} missing in {deny:?}");
        }
        // MultiEdit no longer exists in Claude Code; a deny rule for it only prints a warning.
        assert!(!deny.iter().any(|d| d == "MultiEdit"), "{deny:?}");
        let log = FakeRuntime::new(fake_path(&fx)).log();
        let start = log.iter().find(|e| e.op == "start_agent").unwrap();
        let args: Vec<&str> = start.args["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        assert!(args.windows(2).any(|p| p == ["--model", "opus"]), "{args:?}");
        // the session is named after the reviewed issue, not after the review issue's own title
        assert!(
            args.windows(2)
                .any(|p| p == ["--name", "review-asf-1-add-greeting"]),
            "{args:?}"
        );
        assert_eq!(
            start.args["name"],
            review.as_str(),
            "the Herdr agent name is unchanged"
        );

        // second call: same issue, same worktree, same (still active) run, no second agent
        let second = w.start_review(&fx.issue, &fx.run).unwrap();
        assert_eq!(second.run.id, first.run.id);
        assert_eq!(reviews(&fx).len(), 1);
        assert_eq!(
            git(root, &["worktree", "list", "--porcelain"])
                .matches("worktree ")
                .count(),
            3
        );
        let log = FakeRuntime::new(fake_path(&fx)).log();
        assert_eq!(log.iter().filter(|e| e.op == "start_agent").count(), 1);
    }

    /// The `claude` arguments of the one `start_agent` call in the fake runtime's log.
    fn started_args(fx: &Fx) -> Vec<String> {
        let log = FakeRuntime::new(fake_path(fx)).log();
        let start = log.iter().find(|e| e.op == "start_agent").unwrap();
        start.args["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_reviewer_joins_remote_control_under_its_session_name_only_when_switched_on() {
        let mut fx = fixture();
        fx.ctx.config.worker.remote_control = true;
        worker(&fx).start_review(&fx.issue, &fx.run).unwrap();
        let args = started_args(&fx);
        let name = "review-asf-1-add-greeting";
        assert!(args.windows(2).any(|p| p == ["--name", name]), "{args:?}");
        assert!(
            args.windows(2).any(|p| p == ["--remote-control", name]),
            "{args:?}"
        );

        let fx = fixture();
        worker(&fx).start_review(&fx.issue, &fx.run).unwrap();
        let args = started_args(&fx);
        assert!(
            !args.iter().any(|a| a.starts_with("--remote-control")),
            "off by default: {args:?}"
        );
    }

    #[test]
    fn start_review_after_an_aborted_review_run_starts_a_new_run_on_the_same_issue() {
        let fx = fixture();
        let w = worker(&fx);
        let first = w.start_review(&fx.issue, &fx.run).unwrap();
        w.abort(&first.run.issue_id).unwrap();
        let again = w.start_review(&fx.issue, &fx.run).unwrap();
        assert_eq!(again.run.issue_id, first.run.issue_id);
        assert_ne!(again.run.id, first.run.id);
        assert_eq!(again.run.state, RunState::Working);
        assert_eq!(reviews(&fx).len(), 1);
    }

    #[test]
    fn settings_that_cannot_be_rewritten_stay_as_they_were() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let policy = r#"{"permissions":{"deny":["x"]}}"#;
        std::fs::write(&path, policy).unwrap();
        // the file the new text is written to first cannot be made
        std::fs::create_dir(dir.path().join("settings.json.tmp")).unwrap();
        let vars = [("A".to_string(), "1".to_string())];
        assert!(add_to_settings_env(&path, &vars).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), policy);
    }
}
