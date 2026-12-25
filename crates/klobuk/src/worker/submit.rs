//! Typing a prompt into a session and confirming that it was submitted.

use super::*;

/// Extra submit-key presses a kick-off gets before the start gives up. The submission inside
/// `agent prompt` counts as the first press.
const KICKOFF_ENTERS: usize = 1;

/// How long `ensure_submitted` waits for the agent to take the kick-off before it looks at the pane
/// and presses the submit key (capped by `start_timeout_ms`). Herdr may report a submission that did
/// work up to ~90 s late, but a prompt it typed and did not submit sat unsent for the whole start
/// budget on asf-155, asf-157, asf-164 and asf-173; the owner chose the key after this window.
const KICKOFF_FIRST_WINDOW_MS: u64 = 15_000;

/// How long a typed prompt that is nowhere on the pane may take to be drawn (capped by
/// `start_timeout_ms`), and how often the pane is read while a prompt is being confirmed.
const PROMPT_DRAW_MS: u64 = 2_000;

const PROMPT_POLL_MS: u64 = 500;

/// Event for a typed prompt that still stood in the input box after the state lag: Enter was pressed
/// again. Its payload has `what`: `start` (the start prompt) or `prompt` (typed into a running session).
pub const PROMPT_RESUBMITTED: &str = "run.prompt_resubmitted";

/// Event for a prompt that is still in the input box after that second Enter: it was not submitted.
/// Same payload as [`PROMPT_RESUBMITTED`].
pub const PROMPT_UNSENT: &str = "run.prompt_unsent";

/// Event for a typed prompt whose submit could not be confirmed because the screen could not be read.
/// No key is pressed then. Its payload has `what` and the `error` of the read.
pub const PROMPT_UNCONFIRMED: &str = "run.prompt_unconfirmed";

/// Why a kick-off that Herdr did not see start gets no submit key now: `None` when it should get one.
/// The agent must be `idle` (a dialog Herdr cannot classify is not ours to answer), the key limit must
/// not be used up and the line must stand in the input box. `seen` is `None` for an unreadable screen.
fn submit_withheld(info: &AgentInfo, seen: Option<Input>, pressed: usize) -> Option<&'static str> {
    if pressed >= KICKOFF_ENTERS {
        return Some("no further key: the submit key limit is used up");
    }
    if info.state != AgentState::Idle {
        return Some("no key: state not idle");
    }
    match seen {
        Some(Input::Held) => None,
        Some(Input::Left) => Some("no key: the kick-off line left the input box"),
        Some(Input::Unseen) => Some("no key: kick-off line not found on the pane"),
        None => Some("no key: the screen could not be read"),
    }
}

impl<'a> Worker<'a> {
    /// Types the kick-off prompt and makes sure Claude took it. `agent prompt --wait` has two ways to
    /// end without seeing the agent work: `agent_prompt_stalled` (no `working`/`blocked` within 5 s of
    /// the submission) and `timeout` (its own clock ran out). In both the text may sit in Claude's input
    /// box with the Enter swallowed, so neither counts as delivered: `ensure_submitted` looks at the
    /// agent and presses the submit key. The prompt itself is never typed twice. A `working` answer is
    /// not taken at its word either: `confirm_submitted` looks at the input box every time.
    pub(super) fn send_kickoff(
        &self,
        run: &Run,
        handle: &AgentHandle,
        text: &str,
        what: &str,
    ) -> Result<AgentInfo, RuntimeError> {
        let agent = match self.rt.prompt(
            handle,
            text,
            &[AgentState::Working],
            self.ctx.config.worker.prompt_timeout_ms,
        ) {
            Ok(a) => a,
            Err(RuntimeError::Timeout(_) | RuntimeError::Stalled(_)) => {
                self.ensure_submitted(run, handle, text, what)?
            }
            Err(e) => return Err(e),
        };
        self.confirm_submitted(run, handle, text, what)?;
        Ok(agent)
    }

    /// After a kick-off that Herdr could not see start. The runtime reports a state change late, so the
    /// first thing to do is wait for the agent to turn `working`, `blocked` (a dialog took over, the
    /// watch loop answers it) or `done`, but only for `KICKOFF_FIRST_WINDOW_MS` (capped by the start
    /// budget `start_timeout_ms`). An agent that is `idle` then, with the kick-off line still in the
    /// input box, gets the submit key, once (`KICKOFF_ENTERS`), followed by a wait for what is left of
    /// the budget. A check that withholds the key (`submit_withheld`) while budget is left only extends
    /// the wait: the screen is looked at again at the end of the budget, so a pane that becomes
    /// interactive late still gets its key. `unknown` never gets one: Enter on a dialog Herdr cannot
    /// classify could answer it with its default. A line that has left the box was submitted: when the
    /// state never follows, the agent is taken as it is. Whatever is left ends in a `Timeout` naming the
    /// last state seen, the key presses and the check that withheld the key; it becomes the BLOCKER text.
    fn ensure_submitted(
        &self,
        run: &Run,
        handle: &AgentHandle,
        text: &str,
        what: &str,
    ) -> Result<AgentInfo, RuntimeError> {
        let budget = self.ctx.config.worker.start_timeout_ms;
        let first = budget.min(KICKOFF_FIRST_WINDOW_MS);
        let (mut window, mut left) = (first, budget - first);
        let taken = [AgentState::Working, AgentState::Blocked, AgentState::Done];
        let mut pressed = 0;
        loop {
            match self.rt.wait(handle, &taken, window) {
                Ok(a) if taken.contains(&a.state) => return Ok(a),
                Ok(_) | Err(RuntimeError::Timeout(_)) => {}
                Err(e) => return Err(e),
            }
            let info = self.rt.info(handle)?;
            if taken.contains(&info.state) {
                return Ok(info);
            }
            let seen = self
                .rt
                .read_visible(handle)
                .ok()
                .map(|screen| input_state(&screen, text));
            match submit_withheld(&info, seen, pressed) {
                None => {
                    self.press_enter_again(run, handle, what)?;
                    pressed += 1;
                    // the key needs time to show: what is left of the budget, at least one first window
                    (window, left) = (left.max(first), 0);
                }
                Some(_) if pressed == 0 && left > 0 => (window, left) = (left, 0),
                // submitted, and only the state is late: such a run is left alone
                Some(_) if seen == Some(Input::Left) => return Ok(info),
                Some(why) => {
                    if pressed > 0 && seen == Some(Input::Held) {
                        self.prompt_event(PROMPT_UNSENT, run, json!({ "what": what }));
                    }
                    return Err(RuntimeError::Timeout(format!(
                        "kick-off prompt not submitted: agent still {} after {pressed} submit key press(es) ({why})",
                        info.state
                    )));
                }
            }
        }
    }

    /// Confirms from the screen that a typed prompt was submitted. The agent state does not prove it:
    /// it has read `working` while the start prompt still stood in the input box. A prompt that stays
    /// there gets Enter once more; one that stays even then is a `Timeout`. A screen that cannot be
    /// read gets no key and no verdict, only its event. `what` is `start` or `prompt` (see
    /// [`PROMPT_RESUBMITTED`]).
    pub(super) fn confirm_submitted(
        &self,
        run: &Run,
        h: &AgentHandle,
        text: &str,
        what: &str,
    ) -> Result<(), RuntimeError> {
        let mut pressed = false;
        loop {
            match self.input_clears(h, text) {
                Ok(true) => return Ok(()),
                // Enter on a pane nobody can see might answer a dialog
                Err(e) => {
                    let payload = json!({ "what": what, "error": e.to_string() });
                    self.prompt_event(PROMPT_UNCONFIRMED, run, payload);
                    return Ok(());
                }
                Ok(false) if !pressed => {
                    self.press_enter_again(run, h, what)?;
                    pressed = true;
                }
                Ok(false) => break,
            }
        }
        self.prompt_event(PROMPT_UNSENT, run, json!({ "what": what }));
        let name = if what == "start" { "start prompt" } else { "prompt" };
        Err(RuntimeError::Timeout(format!(
            "the {name} is still in the input after a second Enter; it was not submitted"
        )))
    }

    /// Reads the screen until `text` is out of the input box: `false` when it still stands there after
    /// the state lag the start flow waits out (`KICKOFF_FIRST_WINDOW_MS`, capped by
    /// `start_timeout_ms`), an error when the screen could not be read at the end of that time.
    fn input_clears(&self, h: &AgentHandle, text: &str) -> Result<bool, RuntimeError> {
        let budget = self.ctx.config.worker.start_timeout_ms;
        let held_for = Duration::from_millis(budget.min(KICKOFF_FIRST_WINDOW_MS));
        let drawn_in = Duration::from_millis(budget.min(PROMPT_DRAW_MS));
        let began = Instant::now();
        loop {
            let seen = self.rt.read_visible(h).map(|screen| input_state(&screen, text));
            let limit = match seen {
                Ok(Input::Left) => return Ok(true),
                Ok(Input::Unseen) => drawn_in,
                Ok(Input::Held) | Err(_) => held_for,
            };
            let left = limit.saturating_sub(began.elapsed());
            if left.is_zero() {
                return seen.map(|state| state != Input::Held);
            }
            thread::sleep(left.min(Duration::from_millis(PROMPT_POLL_MS)));
        }
    }

    fn press_enter_again(&self, run: &Run, h: &AgentHandle, what: &str) -> Result<(), RuntimeError> {
        self.rt.send_keys(h, &["enter"])?;
        self.prompt_event(PROMPT_RESUBMITTED, run, json!({ "what": what }));
        Ok(())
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

    pub(super) fn deliver(&self, run: &Run, h: &AgentHandle, text: &str) -> Result<(), AppError> {
        match self.rt.prompt(
            h,
            text,
            &[AgentState::Working],
            self.ctx.config.worker.prompt_timeout_ms,
        ) {
            // neither says where the text is: `confirm_submitted` looks into the input box
            Ok(_) | Err(RuntimeError::Timeout(_) | RuntimeError::Stalled(_)) => {}
            Err(e) => return Err(rt_err(e)),
        }
        self.confirm_submitted(run, h, text, "prompt").map_err(rt_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::tests::*;
    use klobuk_runtime::FakeRuntime;

    /// The fixture's run as a send-back finds it: verified, its agent idle in a pane.
    fn reachable_run(fx: &Fx) {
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
                    state: Some(RunState::Succeeded),
                    workspace_id: Some(ws.workspace_id),
                    pane_id: Some(ws.pane_id),
                    agent_name: Some("asf-1".into()),
                    ..RunPatch::default()
                },
            )
            .unwrap();
    }

    /// The kinds of the `run.prompt_*` events, oldest first.
    fn prompt_events(fx: &Fx) -> Vec<String> {
        fx.ctx
            .store
            .events_since(0, 1000)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .filter(|k| k.starts_with("run.prompt_"))
            .collect()
    }

    /// `agent_prompt_stalled` with the text in the input box, which takes `swallow` Enters to clear.
    fn stall_the_next_prompt(fx: &Fx, swallow: u32) {
        let boxed = "────────\n❯ fix the findings\n────────";
        FakeRuntime::new(fake_path(fx))
            .script(json!({ "prompt": [{"error": "stalled", "box": boxed, "swallow_enter": swallow}] }))
            .unwrap();
    }

    #[test]
    fn a_send_back_the_runtime_saw_stall_tells_of_the_second_enter() {
        let mut fx = fixture();
        fx.ctx.config.worker.start_timeout_ms = 200;
        reachable_run(&fx);
        stall_the_next_prompt(&fx, 0);

        worker(&fx)
            .send_back(&fx.issue.id, "fix the findings", "sent back")
            .unwrap();

        assert_eq!(prompt_events(&fx), [PROMPT_RESUBMITTED]);
    }

    #[test]
    fn a_stalled_send_back_that_stays_in_the_input_is_told_and_fails() {
        let mut fx = fixture();
        fx.ctx.config.worker.start_timeout_ms = 200;
        reachable_run(&fx);
        stall_the_next_prompt(&fx, 99);

        let err = worker(&fx)
            .send_back(&fx.issue.id, "fix the findings", "sent back")
            .unwrap_err();

        assert!(err.message.contains("still in the input"), "{}", err.message);
        assert_eq!(
            enters_sent(&fx),
            1,
            "one more Enter, not a second one for the stall"
        );
        assert_eq!(prompt_events(&fx), [PROMPT_RESUBMITTED, PROMPT_UNSENT]);
    }

    fn enters_sent(fx: &Fx) -> usize {
        let log = FakeRuntime::new(fake_path(fx)).log();
        log.iter().filter(|e| e.op == "send_keys").count()
    }

    #[test]
    fn a_stalled_send_back_whose_prompt_left_the_input_gets_no_key() {
        // Herdr saw no `working` in time, but the prompt is in the history above an empty box
        let mut fx = fixture();
        fx.ctx.config.worker.start_timeout_ms = 200;
        reachable_run(&fx);
        let boxed = "────────\n❯ \n────────";
        FakeRuntime::new(fake_path(&fx))
            .script(json!({ "prompt": [{"error": "stalled", "box": boxed}] }))
            .unwrap();

        worker(&fx)
            .send_back(&fx.issue.id, "fix the findings", "sent back")
            .unwrap();

        assert_eq!(enters_sent(&fx), 0);
        assert!(prompt_events(&fx).is_empty(), "{:?}", prompt_events(&fx));
    }
}
