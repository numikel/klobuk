//! Recovering a turn that ended on an API or network error, or on a usage limit.

use super::*;

/// Event for the first sight of an agent whose turn ended on an API or network error. Its payload
/// has the `error` line, the run's `tool_calls` (what tells one outage from the next: any progress
/// moves it), the `resends` done so far and `due_at`, when the next resend may go out.
pub const API_ERROR: &str = "run.api_error";

/// Event for a turn sent again after such an error. Same payload as [`API_ERROR`] plus the `what` that
/// was sent (`kickoff` or `continue`); `resends` counts this one.
pub const API_RESEND: &str = "run.api_resend";

// ---- a turn that ends on an API or network error ---------------------------------------------------
//
// Claude Code prints `API Error: ...` where a reply would be and returns to the prompt, so Herdr calls
// the agent idle and the run looks `working` for good. The fix is always to send the turn again.

/// Lines read from the pane of an idle agent to look for the error.
pub(super) const API_PANE_LINES: u32 = 30;

/// Wait before the first resend; every further one doubles it (1, 2, 4, 8, ... minutes).
const API_BACKOFF_S: u64 = 60;

/// What an agent is told when its last turn (not the kick-off) ended on an API error.
pub(super) const API_CONTINUE: &str = "Your last turn ended with an API error; continue where you left off. The error may have \
     cut off a step before you made it, so first check git status and diff, your klobuk inbox if your brief uses it, and any \
     command you left running (wait for it, do not start it twice). If a QUESTION of yours has no ANSWER and no dialog is \
     open, ask it again in your question dialog. Do not redo finished work; you are done only when your brief says so.";

// ---- a turn that ends because the account's usage limit was reached ----

/// What an agent is told once the limit that stopped it has reset.
pub(super) const LIMIT_CONTINUE: &str = "The usage limit has reset; continue where you left off. Hours may have passed and a step \
     may have been cut off before you made it, so first check git status and diff, your klobuk inbox if your brief uses it, \
     and any command you left running (wait for it, do not start it twice). If a QUESTION of yours has no ANSWER and no \
     dialog is open, ask it again in your question dialog. Do not redo finished work; you are done only when your brief says \
     so.";

/// Waited past the reset before the continue message, for a clock that runs a little ahead.
const LIMIT_MARGIN_S: i64 = 30;

/// A pane that still ends on the same limit message this long after the continue message is not going
/// to move by itself.
const LIMIT_GRACE_S: i64 = 600;

/// Event for an agent whose turn ended on a usage-limit message. Its payload has the `window`, the
/// `message` as printed, the run's `tool_calls` and `resume_at`, when the continue message is due.
const LIMIT_PAUSED: &str = "run.limit_paused";

/// A turn that is over while the loop is paused, and waits for what the loop holds back: an answer, or
/// the resend after an API error. Not named
/// `run.api_*`, whose events count the back-off.
pub(super) const TURN_HELD: &str = "run.turn_held";

/// Event for the continue message sent after such a pause (`message`, `tool_calls`).
const LIMIT_CONTINUED: &str = "run.limit_continued";

/// Whether `run` sits until the loop sends it something it holds back: a fix, the prompt to go on in a
/// reopened session, the owner's answer, or the turn that ended on an API error.
pub(crate) fn waits_to_be_sent(ctx: &Ctx, run: &Run) -> Result<bool, AppError> {
    let worker = Worker::new(ctx)?;
    if worker.held_prompt(run)?.is_some() || worker.go_on_due(run)? {
        return Ok(true);
    }
    turn_waits(ctx, run, &[API_ERROR, API_RESEND, ANSWER_SENT, TURN_HELD])
}

/// Whether the newest of the `kinds` events of `run` says that the turn it is still at is over and
/// waits to be sent on: nothing was sent since, and no tool was called.
pub(super) fn turn_waits(ctx: &Ctx, run: &Run, kinds: &[&str]) -> Result<bool, AppError> {
    Ok(events_of(ctx, &run.issue_id, kinds)?
        .iter()
        .rev()
        .find(|e| e.run_id.as_deref() == Some(run.id.as_str()))
        .filter(|e| e.kind != API_RESEND && e.kind != ANSWER_SENT)
        .filter(|e| e.payload["tool_calls"].as_i64() == Some(run.tool_calls))
        .is_some_and(|e| e.payload["gave_up"].as_bool() != Some(true)))
}

/// The usage window `run` stands at: the limit ended its turn, and it has made no tool call and got no
/// continue message since. `None` for a run that goes on.
pub(crate) fn limit_stop(ctx: &Ctx, run: &Run) -> Result<Option<WindowKind>, AppError> {
    let events = events_of(ctx, &run.issue_id, &[LIMIT_PAUSED, LIMIT_CONTINUED])?;
    Ok(events
        .iter()
        .rev()
        .find(|e| e.run_id.as_deref() == Some(run.id.as_str()))
        .filter(|e| e.kind == LIMIT_PAUSED)
        .filter(|e| e.payload["tool_calls"].as_i64() == Some(run.tool_calls))
        .and_then(|e| serde_json::from_value(e.payload["window"].clone()).ok()))
}

/// The wait before the resend that follows `resends` earlier ones.
fn api_backoff_s(resends: u32) -> u64 {
    API_BACKOFF_S.saturating_mul(1 << resends.min(16))
}

/// `secs` from now, as an RFC 3339 string.
fn rfc3339_in(secs: u64) -> String {
    (OffsetDateTime::now_utc() + time::Duration::seconds(i64::try_from(secs).unwrap_or(i64::MAX / 2)))
        .replace_nanosecond(0)
        .ok()
        .and_then(|t| t.format(&Rfc3339).ok())
        .unwrap_or_else(now_rfc3339)
}

impl<'a> Worker<'a> {
    /// An agent that is idle although its run is `working`: when its last turn ended on a transient
    /// API or network error, the turn is sent again (see [`api_error_ending`]). The kick-off prompt goes
    /// out again for a run whose hooks never fired (`tool_calls == 0`), a short continue message for any
    /// other. Only into an empty input box: text there is the human's (or the kick-off line that Claude
    /// Code put back, which only needs its Enter).
    ///
    /// The state is in the events of the run, so a restarted `klobuk serve` goes on where it stopped: the
    /// first sight of the error writes [`API_ERROR`] (wait 1 min), every resend [`API_RESEND`] (wait
    /// twice as long as the one before), and the newest event says how many resends were done and when
    /// the next one is due. An event that carries other `tool_calls` than the run has now belongs to an
    /// outage the agent got over. After `worker.api_retries` resends the next sight of the error stalls
    /// the run with a BLOCKER. No run attempt and no review round is used.
    pub(super) fn recover_api_error(
        &self,
        run: &Run,
        h: &AgentHandle,
    ) -> Result<Option<Transition>, AppError> {
        let Ok(screen) = self.rt.read(h, API_PANE_LINES) else {
            return Ok(None);
        };
        let Some(end) = api_error_ending(&screen) else {
            return Ok(None);
        };
        // nothing is sent while the loop is paused for the usage limits, and no resend is counted
        if self.ctx.pause().is_some() {
            self.note_turn_held(run)?;
            return Ok(None);
        }
        let events = events_of(self.ctx, &run.issue_id, &[API_ERROR, API_RESEND])?;
        let current = events
            .iter()
            .rev()
            .find(|e| e.run_id.as_deref() == Some(run.id.as_str()))
            .filter(|e| e.payload["tool_calls"].as_i64() == Some(run.tool_calls))
            .filter(|e| e.payload["gave_up"].as_bool() != Some(true));
        let Some(last) = current else {
            self.api_event(API_ERROR, run, &end.error, 0, "", false)?;
            return Ok(None);
        };
        let resends = last.payload["resends"].as_u64().unwrap_or(0) as u32;
        let max = self.ctx.config.worker.api_retries;
        let (from, to) = (run.state, RunState::Stalled);
        if resends >= max {
            let reason = format!(
                "{}; the turn was sent again {resends} time(s) without success",
                end.error
            );
            self.api_event(API_ERROR, run, &end.error, resends, "", true)?;
            self.set_state(run, RunState::Stalled, Some(reason.clone()))?;
            self.blocker(
                run,
                format!(
                    "The agent of {id} cannot reach the API: its turn ended on `{error}` and sending it again {resends} time(s) \
                     did not help (`worker.api_retries` is {max}). The run is stalled. When the connection is back, send the \
                     turn with `klobuk run nudge {id}` (or `klobuk run reply {id} <text>`); that puts the run back to working.",
                    id = run.issue_id,
                    error = end.error
                ),
            )?;
            return Ok(Some(Transition {
                run_id: run.id.clone(),
                issue_id: run.issue_id.clone(),
                from,
                to,
                detail: reason,
            }));
        }
        let due = last.payload["due_at"]
            .as_str()
            .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok());
        if due.is_some_and(|d| OffsetDateTime::now_utc() < d) {
            return Ok(None);
        }
        let (what, text) = if run.tool_calls == 0 {
            ("kickoff", kickoff_text(&run.issue_id))
        } else {
            ("continue", API_CONTINUE.to_string())
        };
        let probe: String = dense(&text).chars().take(KICKOFF_PROBE_CHARS).collect();
        if !end.input.is_empty() && !dense(&end.input).starts_with(&probe) {
            return Ok(None); // somebody is typing: not ours to send over
        }
        let n = resends + 1;
        // written before the send: a crash in it must not turn into a resend on every tick
        self.api_event(API_RESEND, run, &end.error, n, what, false)?;
        let sent = if end.input.is_empty() {
            let kind = if what == "kickoff" { "start" } else { "prompt" };
            self.send_kickoff(run, h, &text, kind).map(|_| ())
        } else {
            self.rt.send_keys(h, &["enter"])
        };
        let result = match sent {
            Ok(()) => String::new(),
            Err(e) => format!("; the send failed: {e}"),
        };
        Ok(Some(Transition {
            run_id: run.id.clone(),
            issue_id: run.issue_id.clone(),
            from: run.state,
            to: run.state,
            detail: format!(
                "API error ({}): the {what} prompt was sent again ({n}/{max}), the next one in {} s if it fails{result}",
                end.error,
                api_backoff_s(n)
            ),
        }))
    }

    /// A run whose turn ended on the usage limit stays `working`: it is paused, neither failed nor
    /// stalled. Once the limit has reset, at its time or by hand (see [`Worker::reset_by_hand`]), it gets
    /// one [`LIMIT_CONTINUE`], into an empty input box only.
    /// The state is in the run's events, like that of [`Worker::recover_api_error`], so a restarted
    /// `klobuk serve` goes on where it stopped. A pane that still shows the very same message
    /// [`LIMIT_GRACE_S`] after the continue message stalls the run with a BLOCKER.
    pub(super) fn recover_limit(
        &self,
        run: &Run,
        h: &AgentHandle,
        end: LimitEnding,
    ) -> Result<Option<Transition>, AppError> {
        let events = events_of(self.ctx, &run.issue_id, &[LIMIT_PAUSED, LIMIT_CONTINUED])?;
        let last = events
            .iter()
            .rev()
            .find(|e| e.run_id.as_deref() == Some(run.id.as_str()))
            .filter(|e| e.payload["tool_calls"].as_i64() == Some(run.tool_calls))
            .filter(|e| e.payload["message"].as_str() == Some(end.line.as_str()));
        let transition = |to: RunState, detail: String| Transition {
            run_id: run.id.clone(),
            issue_id: run.issue_id.clone(),
            from: run.state,
            to,
            detail,
        };
        let now = OffsetDateTime::now_utc();
        let Some(last) = last else {
            let resume = self.note_limit(run, &end)?;
            return Ok(Some(transition(
                run.state,
                format!(
                    "usage limit reached ({} window): paused, continues {}",
                    end.window.label(),
                    local_time(resume, local_now())
                ),
            )));
        };
        let since = |text: &str| OffsetDateTime::parse(text, &Rfc3339).ok();
        if last.kind == LIMIT_CONTINUED {
            if since(&last.ts).is_none_or(|at| (now - at).whole_seconds() < LIMIT_GRACE_S) {
                return Ok(None);
            }
            let reason = format!("{}; the continue message did not move the agent", end.line);
            self.set_state(run, RunState::Stalled, Some(reason.clone()))?;
            self.blocker(
                run,
                format!(
                    "The agent of {id} still shows `{line}` after the continue message. The run is stalled. When the \
                     limit has reset, send `klobuk run reply {id} <text>`; that puts the run back to working.",
                    id = run.issue_id,
                    line = end.line
                ),
            )?;
            return Ok(Some(transition(RunState::Stalled, reason)));
        }
        // asked before the wait is judged: while paused this is what brings the reading of a reset
        if self.ctx.pause().is_some() {
            return Ok(None);
        }
        let due = last.payload["resume_at"].as_str().and_then(since);
        if due.is_some_and(|d| now < d)
            && !since(&last.ts).is_some_and(|at| self.reset_by_hand(end.window, at))
        {
            return Ok(None);
        }
        let probe: String = dense(LIMIT_CONTINUE).chars().take(KICKOFF_PROBE_CHARS).collect();
        if !end.input.is_empty() && !dense(&end.input).starts_with(&probe) {
            return Ok(None); // somebody is typing: not ours to send over
        }
        // written before the send: a crash in it must not turn into a message on every tick
        self.limit_event(
            LIMIT_CONTINUED,
            run,
            json!({ "message": end.line, "tool_calls": run.tool_calls }),
        )?;
        let sent = if end.input.is_empty() {
            self.send_kickoff(run, h, LIMIT_CONTINUE, "prompt").map(|_| ())
        } else {
            self.rt.send_keys(h, &["enter"])
        };
        let result = match sent {
            Ok(()) => String::new(),
            Err(e) => format!("; the send failed: {e}"),
        };
        Ok(Some(transition(
            run.state,
            format!("the usage limit has reset: the continue message was sent{result}"),
        )))
    }

    /// Whether the shared reading shows that the limits of `window` were reset by hand after `stopped`.
    fn reset_by_hand(&self, window: WindowKind, stopped: OffsetDateTime) -> bool {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        self.ctx
            .limits_file
            .as_ref()
            .and_then(|f| read_limits(&f.path))
            .and_then(|r| r.valid(window, now))
            .is_some_and(|w| reset_since(&w, stopped.unix_timestamp()))
    }

    /// Records the first sight of a limit message: the run's [`LIMIT_PAUSED`] event, and in the shared
    /// reading that the window is used up, so that the whole loop pauses even when the status line has
    /// not said so. Returns when the run is due to go on (Unix seconds).
    fn note_limit(&self, run: &Run, end: &LimitEnding) -> Result<i64, AppError> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let file = self.ctx.limits_file.as_ref().map(|f| f.path.as_path());
        let reported = file
            .and_then(read_limits)
            .and_then(|r| r.valid(end.window, now))
            .map(|w| w.resets_at);
        let resets_at = reported.unwrap_or_else(|| resume_after(end.window, &end.line, local_now()));
        if let Some(path) = file {
            let mut full = Reading::default();
            full.set(
                end.window,
                Window {
                    used_percentage: 100.0,
                    resets_at,
                    observed_at: now,
                    // the pane of a factory session said so
                    source: Source::Session,
                },
            );
            if let Err(e) = record_limits(path, full) {
                telemetry::warn(&format!("klobuk: cannot record the usage limits: {e}"));
            }
        }
        let resume = resets_at.saturating_add(LIMIT_MARGIN_S);
        let resume_at = OffsetDateTime::from_unix_timestamp(resume)
            .ok()
            .and_then(|t| t.format(&Rfc3339).ok())
            .unwrap_or_else(now_rfc3339);
        self.limit_event(
            LIMIT_PAUSED,
            run,
            json!({
                "window": end.window,
                "message": end.line,
                "tool_calls": run.tool_calls,
                "resume_at": resume_at,
            }),
        )?;
        Ok(resume)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::tests::*;

    #[test]
    fn the_wait_between_resends_doubles_from_one_minute() {
        let waits: Vec<u64> = (0..5).map(api_backoff_s).collect();
        assert_eq!(waits, [60, 120, 240, 480, 960]);
        assert_eq!(
            api_backoff_s(u32::MAX),
            60 << 16,
            "a huge count does not overflow"
        );
    }

    #[test]
    fn a_run_that_stands_at_a_usage_limit_names_its_window_until_it_takes_a_turn() {
        use klobuk_core::limits::WindowKind;
        for (line, window) in [
            (
                "You've hit your session limit · resets 3:45pm",
                WindowKind::FiveHour,
            ),
            (
                "You've hit your weekly limit · resets Mon 12:00am",
                WindowKind::Weekly,
            ),
        ] {
            let fx = fixture();
            parked(&fx, "idle");
            turn_ended(&fx, false);
            assert_eq!(limit_stop(&fx.ctx, &now_run(&fx)).unwrap(), None);
            shows(&fx, "idle", &pane_after(line, ""));
            tick_watch(&fx);
            let mut run = now_run(&fx);
            assert_eq!(limit_stop(&fx.ctx, &run).unwrap(), Some(window), "{line}");
            run.tool_calls += 1;
            assert_eq!(limit_stop(&fx.ctx, &run).unwrap(), None, "it went on");
        }
    }

    #[test]
    fn a_turn_that_ended_on_an_api_error_during_a_pause_waits_to_be_sent() {
        let mut fx = fixture();
        parked(&fx, "idle");
        turn_ended(&fx, false);
        shows(&fx, "idle", &pane_after("API Error: Request timed out.", ""));
        pause(&mut fx);
        tick_watch(&fx);
        tick_watch(&fx);
        assert_eq!(
            prompts(&fx),
            Vec::<String>::new(),
            "nothing is sent during a pause"
        );
        let mut run = now_run(&fx);
        assert!(waits_to_be_sent(&fx.ctx, &run).unwrap());
        run.tool_calls += 1;
        assert!(!waits_to_be_sent(&fx.ctx, &run).unwrap(), "it went on");
    }
}
