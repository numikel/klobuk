//! A start that was cut off: the process starting a session holds a lock of the operating system on a
//! file of the issue until the start is over. The system frees it when the process ends, however it
//! ends, so a run that is still `starting` with the lock free has nobody left to start it. No process id
//! is kept, so one that is used again cannot make a dead start look alive.

use std::collections::BTreeMap;
use std::fs::{File, TryLockError};

use super::launch::workspace_label;
use super::*;

/// The note of the claim a worker's start takes: a claim with it and no run is a start cut off early.
pub(super) const START_NOTE: &str = "klobuk run start";

const CUT_OFF: &str =
    "the start was cut off before the session was up; it can be started again from its branch";

/// Event for an issue freed after a start that was cut off before it had a run.
pub(crate) const START_CUT_OFF: &str = "start.cut_off";

pub(crate) const CUT_OFF_EARLY: &str = "a start was cut off before it had a run; the issue is free again";

/// How the script begins that Herdr 0.9.5 starts an idle PowerShell pane with, to wrap its prompt.
const HERDR_PROMPT: &str = "if ($null -eq $global:__HerdrOriginalPrompt)";

/// Whether the pane runs a shell and nothing else: no program, and no script or command of the shell
/// but the one Herdr puts there itself.
/// A runtime that names no process says nothing, so that is no.
fn only_a_shell(lines: &[Vec<String>]) -> bool {
    const SHELLS: [&str; 8] = ["pwsh", "powershell", "cmd", "bash", "zsh", "sh", "fish", "nu"];
    let shell = |argv: &Vec<String>| {
        let mut args = argv.iter();
        let program = args.next().map(|p| p.replace('\\', "/").to_lowercase());
        let name = program.as_deref().and_then(|p| p.rsplit('/').next());
        // a login shell is named `-bash`
        let name = name.map(|n| n.trim_start_matches('-').trim_end_matches(".exe"));
        let Some(name) = name.filter(|n| SHELLS.contains(n)) else {
            return false;
        };
        let args: Vec<&str> = args.map(String::as_str).collect();
        match args[..] {
            ["-NoExit", "-Command", script] if matches!(name, "pwsh" | "powershell") => {
                script.starts_with(HERDR_PROMPT)
            }
            _ => args.iter().all(|a| a.starts_with('-')),
        }
    };
    !lines.is_empty() && lines.iter().all(shell)
}

/// Held while a start of its issue goes on; dropping it, or the end of the process, frees the lock.
pub(super) struct StartLock(#[allow(dead_code)] File);

impl Worker<'_> {
    /// Takes the start lock of `id`; `None` while another start of it (or its clean-up) holds it.
    pub(super) fn start_lock(&self, id: &IssueId) -> Result<Option<StartLock>, AppError> {
        let dir = self.ctx.root.join(FACTORY_DIR).join(RUNS_DIR);
        std::fs::create_dir_all(&dir)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("start-{id}.lock")))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(StartLock(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Ends every start that no process carries out any more: its run fails and its issue is free, so
    /// that a new attempt can start. Going on with it instead would mean typing into a pane without
    /// knowing whether the prompt already reached the agent.
    pub(super) fn end_cut_off_starts(&self) -> Result<Vec<Transition>, AppError> {
        let store = &self.ctx.store;
        let mut ended = Vec::new();
        for run in store.runs(None, true)? {
            if run.state != RunState::Starting {
                continue;
            }
            let Some(_lock) = self.start_lock(&run.issue_id)? else {
                continue;
            };
            // the start may have ended between the listing and the lock
            let Some(run) = store.get_run(&run.id)?.filter(|r| r.state == RunState::Starting) else {
                continue;
            };
            if let Some(issue) = store.get_issue(&run.issue_id)? {
                if self.close_cut_off(&run, &issue) {
                    ended.push(self.lose_run(&run, &issue, CUT_OFF)?);
                }
            }
        }
        self.free_claims_without_a_run()?;
        Ok(ended)
    }

    /// Closes what the start of `run` opened and left to a shell, its ids recorded or not: a workspace
    /// labelled as this start labels it, standing in the worktree, that runs nothing else, and the one
    /// that holds the run's own session. `false` when the runtime cannot say or do it: the run is left
    /// for the next pass, so that no second agent joins a session that may be there.
    fn close_cut_off(&self, run: &Run, issue: &Issue) -> bool {
        let cwd = self.ctx.root.join(&run.worktree);
        let label = workspace_label(issue);
        let closed = self.rt.workspaces_of(&label, &cwd).and_then(|panes| {
            let mut idle: BTreeMap<String, bool> = BTreeMap::new();
            for pane in panes {
                let handle = AgentHandle {
                    name: pane.pane_id.clone(),
                    pane_id: pane.pane_id,
                    workspace_id: pane.workspace_id.clone(),
                };
                let shell = only_a_shell(&self.rt.command_lines(&handle)?);
                *idle.entry(pane.workspace_id).or_insert(true) &= shell;
            }
            for (workspace, idle) in idle {
                if idle {
                    match self.rt.close_workspace(&workspace) {
                        Ok(()) | Err(RuntimeError::NotFound(_)) => {}
                        Err(e) => return Err(e),
                    }
                } else if run.workspace_id.as_ref() != Some(&workspace) {
                    // the recorded one is judged below and by `lose_run`, which records it
                    let payload = json!({ "workspace_id": workspace, "reason": NOT_THE_SESSION });
                    record_workspace(self.ctx, WORKSPACE_LEFT_OPEN, run, payload);
                }
            }
            // `lose_run` gives a run up whatever becomes of its workspace, so a session that is up is
            // closed here, where a failure still holds the run
            match look_at_workspace(self.ctx, &*self.rt, run) {
                Stored::Own(own) => match self.rt.close_workspace(&own.workspace_id) {
                    Ok(()) | Err(RuntimeError::NotFound(_)) => Ok(()),
                    Err(e) => Err(e),
                },
                Stored::Unknown(e) => Err(e),
                Stored::NotOwn | Stored::Gone => Ok(()),
            }
        });
        if let Err(e) = &closed {
            telemetry::warn(&format!(
                "klobuk: the cut-off start of {} is left for later: {e}",
                run.issue_id
            ));
        }
        closed.is_ok()
    }

    /// The claim a start takes before it has a run: left behind when the start is cut off that early.
    fn free_claims_without_a_run(&self) -> Result<(), AppError> {
        let store = &self.ctx.store;
        let left = |id: Option<&IssueId>| -> Result<Vec<IssueId>, AppError> {
            Ok(store
                .active_claims()?
                .into_iter()
                .filter(|c| c.run_id.is_none() && c.note.as_deref() == Some(START_NOTE))
                .filter(|c| id.is_none_or(|id| &c.issue_id == id))
                .map(|c| c.issue_id)
                .collect())
        };
        for id in left(None)? {
            let Some(_lock) = self.start_lock(&id)? else {
                continue;
            };
            // a run without its claim yet is a cut-off start too, and was ended above
            if left(Some(&id))?.is_empty() || !store.runs(Some(&id), true)?.is_empty() {
                continue;
            }
            store.release(&id)?;
            // the Log leaves STATUS comments out, so the event is what it shows
            store.append_event(&NewEvent {
                kind: START_CUT_OFF.into(),
                issue_id: Some(id.clone()),
                run_id: None,
                actor: Some(LANE_ORCHESTRATOR.into()),
                payload: json!({}),
            })?;
            store.add_comment(&NewComment {
                issue_id: id,
                author: LANE_ORCHESTRATOR.to_string(),
                kind: CommentType::Status,
                to_lane: LANE_ALL.to_string(),
                body: CUT_OFF_EARLY.into(),
                reply_to: None,
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::only_a_shell;

    fn idle(argv: &[&str]) -> bool {
        only_a_shell(&[argv.iter().map(ToString::to_string).collect()])
    }

    #[test]
    fn a_shell_with_nothing_but_herdrs_own_prompt_script_is_idle() {
        let exe = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        // as `herdr pane process-info` reports an idle pane (0.9.5, Windows), the script shortened
        let herdr = "if ($null -eq $global:__HerdrOriginalPrompt) { function global:prompt { } }";
        assert!(idle(&[exe, "-NoExit", "-Command", herdr]));
        assert!(idle(&["pwsh.exe", "-NoExit", "-Command", herdr]));
        assert!(idle(&["-bash"]));
        assert!(idle(&["/usr/bin/zsh", "-l"]));

        assert!(!idle(&[exe, "-NoExit", "-Command", "./watch.ps1"]));
        assert!(!idle(&["pwsh", "-File", "watch.ps1"]));
        assert!(!idle(&["bash", "-c", herdr]));
        assert!(!idle(&["vim", "notes.txt"]));
        assert!(!only_a_shell(&[]));
    }
}
