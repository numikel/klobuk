//! Questions to the owner: their records, the answers, scope grants and the wait for them.

use super::*;

/// Event the hook records when the AskUserQuestion call `tool_use_id` returned; payload `{tool_use_id}`.
pub(crate) const DIALOG_RETURNED: &str = "dialog.returned";

/// The comment a `blocked` run waits on the owner with, when it waits that way (the worker ended its
/// turn), not on a dialog or a prompt.
pub(crate) fn owner_wait_of(store: &impl IssueStore, run: &Run) -> Result<Option<i64>, AppError> {
    if run.state != RunState::Blocked {
        return Ok(None);
    }
    let Some(waits) = store.last_run_event(&run.id, OWNER_WAIT)? else {
        return Ok(None);
    };
    // any later change of state (a dialog, a resume) ends the episode
    if store
        .last_run_event(&run.id, "run.state")?
        .is_some_and(|s| s.seq > waits.seq)
    {
        return Ok(None);
    }
    Ok(waits.payload["comment_id"].as_i64())
}

/// The questions whose newest dialog was closed, in `events` ordered as the store gives them: a
/// held question asked again keeps its id, so a close counts only until that id is asked again. With
/// `interrupted_only` only a close by Esc counts.
pub(crate) fn closed_dialog_ids(events: &[Event], interrupted_only: bool) -> BTreeSet<i64> {
    let mut closed = BTreeSet::new();
    for e in events {
        if e.kind == DIALOG_ASKED {
            for id in e.payload["questions"].as_array().into_iter().flatten() {
                if let Some(id) = id["id"].as_i64() {
                    closed.remove(&id);
                }
            }
        } else if e.kind == DIALOG_CLOSED && (!interrupted_only || e.payload["interrupted"] == true) {
            let ids = e.payload["ids"].as_array().into_iter().flatten();
            closed.extend(ids.filter_map(serde_json::Value::as_i64));
        }
    }
    closed
}

/// The recorded questions of the dialog `run` shows: asked, not closed, not answered. The hook records
/// them before the next tick marks the run `blocked`, so the run state is not asked.
pub(crate) fn open_dialog_questions(store: &impl IssueStore, run: &Run) -> Result<Vec<i64>, AppError> {
    // several dialogs can be pending at once: each question is judged by itself
    let events = events_in(store, &run.issue_id, &[DIALOG_ASKED, DIALOG_CLOSED])?;
    let closed = closed_dialog_ids(&events, false);
    let comments = store.comments(&run.issue_id)?;
    let open = crate::tui::snapshot::unanswered_questions(&comments);
    // a set: a held question asked again is recorded again under its id
    let ids: BTreeSet<i64> = events
        .iter()
        .filter(|e| e.kind == DIALOG_ASKED && e.run_id.as_ref() == Some(&run.id))
        .flat_map(|e| e.payload["questions"].as_array().into_iter().flatten())
        .filter_map(|q| q["id"].as_i64())
        .filter(|id| open.contains(id) && !closed.contains(id))
        .collect();
    Ok(ids.into_iter().collect())
}

/// The questions the session of `run` sits on although its run may still look busy: those of an open
/// dialog, and those of a dialog that closed without a choice.
pub(crate) fn asked_in_dialog(store: &impl IssueStore, run: &Run) -> Result<Vec<i64>, AppError> {
    let mut ids = open_dialog_questions(store, run)?;
    let events = events_in(store, &run.issue_id, &[DIALOG_ASKED, DIALOG_CLOSED])?;
    ids.extend(closed_dialog_ids(&events, false));
    Ok(ids)
}

/// What the hook's signals say about the newest dialog of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DialogRecord {
    /// Asked, and no signal that it ended: still open, or the signal never came.
    Open,
    /// The owner interrupted it (Esc): the `Interrupt` hook ran.
    Cancelled,
    /// It returned, the turn ended, or klobuk found it closed. Also: the run asked nothing yet.
    Ended,
}

pub(crate) fn dialog_record(store: &impl IssueStore, run: &Run) -> Result<DialogRecord, AppError> {
    let Some(asked) = store.last_run_event(&run.id, DIALOG_ASKED)? else {
        return Ok(DialogRecord::Ended);
    };
    if store
        .last_run_event(&run.id, DIALOG_RETURNED)?
        .is_some_and(|e| e.seq > asked.seq && e.payload["tool_use_id"] == asked.payload["tool_use_id"])
        || store
            .last_run_event(&run.id, RUN_STOP)?
            .is_some_and(|e| e.seq > asked.seq)
    {
        return Ok(DialogRecord::Ended);
    }
    Ok(match store.last_run_event(&run.id, DIALOG_CLOSED)? {
        Some(e) if e.seq > asked.seq && e.payload["interrupted"] == true => DialogRecord::Cancelled,
        Some(e) if e.seq > asked.seq => DialogRecord::Ended,
        _ => DialogRecord::Open,
    })
}

/// `mode` of a [`DIALOG_ASKED`] event whose questions klobuk holds itself (`[worker] questions`):
/// no window is drawn and the hook waits for the answers in the store. Its questions also keep what was
/// asked, under `ask`.
pub(crate) const HELD: &str = "klobuk";

/// The reason of a run blocked on a prompt while it also has held questions.
pub(crate) const PERMISSION_PROMPT: &str = "waiting on a permission prompt";

/// A waiting hook writes its mark every few seconds; an older one is of a hook that is gone.
const HELD_FRESH_S: i64 = 60;

/// One question klobuk holds for a run whose answer the session has not got yet.
pub(crate) struct HeldQuestion {
    pub id: i64,
    pub text: String,
    /// What was asked, as `AskUserQuestion` gave it: header, options, `multiSelect`.
    pub ask: serde_json::Value,
    pub answer: Option<Comment>,
}

/// The newest ANSWER to `id` from the owner or the orchestrator: an agent cannot answer for them.
pub(crate) fn answer_of(comments: &[Comment], id: i64) -> Option<&Comment> {
    comments
        .iter()
        .filter(|c| c.kind == CommentType::Answer && c.reply_to == Some(id))
        .filter(|c| c.author == LANE_HUMAN || c.author == LANE_ORCHESTRATOR)
        .max_by_key(|c| c.id)
}

/// The ids of the answers that went to a session, or could not.
pub(crate) fn delivered_answers(store: &impl IssueStore, id: &IssueId) -> Result<BTreeSet<i64>, AppError> {
    Ok(events_in(store, id, &[ANSWER_SENT, ANSWER_UNSENT])?
        .iter()
        .filter_map(|e| e.payload["comment_id"].as_i64())
        .collect())
}

/// The questions klobuk holds for `run` that its session has no answer to, answered in the store or
/// not. One the owner interrupted (Esc) is left to the ordinary wait for an open QUESTION.
pub(crate) fn held_questions(store: &impl IssueStore, run: &Run) -> Result<Vec<HeldQuestion>, AppError> {
    // most runs never asked: no scan of the events for them
    if store.last_run_event(&run.id, DIALOG_ASKED)?.is_none() {
        return Ok(Vec::new());
    }
    let events = events_in(store, &run.issue_id, &[DIALOG_ASKED, DIALOG_CLOSED])?;
    let interrupted = closed_dialog_ids(&events, true);
    let asked: BTreeMap<i64, (String, serde_json::Value)> = events
        .iter()
        .filter(|e| e.kind == DIALOG_ASKED && e.run_id.as_ref() == Some(&run.id))
        .filter(|e| e.payload["mode"] == HELD)
        .flat_map(|e| e.payload["questions"].as_array().into_iter().flatten())
        .filter_map(|q| {
            let text = q["text"].as_str()?.to_string();
            Some((q["id"].as_i64()?, (text, q["ask"].clone())))
        })
        .filter(|(id, _)| !interrupted.contains(id))
        .collect();
    if asked.is_empty() {
        return Ok(Vec::new());
    }
    let comments = store.comments(&run.issue_id)?;
    let delivered = delivered_answers(store, &run.issue_id)?;
    Ok(asked
        .into_iter()
        .map(|(id, (text, ask))| HeldQuestion {
            id,
            text,
            ask,
            answer: answer_of(&comments, id).cloned(),
        })
        .filter(|q| q.answer.as_ref().is_none_or(|a| !delivered.contains(&a.id)))
        .collect())
}

fn hold_file(root: &Path, run: &Run) -> PathBuf {
    report_dir(root, &run.issue_id).join("held")
}

/// The mark of the hook that waits for the answers of `run`.
pub(crate) fn hold_mark(root: &Path, run: &Run) {
    let written = std::fs::create_dir_all(report_dir(root, &run.issue_id))
        .and_then(|()| std::fs::write(hold_file(root, run), format!("{}\n{}", run.id, now_rfc3339())));
    if let Err(e) = written {
        telemetry::message(
            Level::Warn,
            Some(&run.issue_id),
            Some(&run.id),
            &format!("klobuk: cannot note that {} waits for answers: {e}", run.issue_id),
        );
    }
}

pub(crate) fn hold_release(root: &Path, run: &Run) {
    let _ = std::fs::remove_file(hold_file(root, run));
}

/// Whether a hook of `run` waits for answers right now.
pub(crate) fn is_held(root: &Path, run: &Run) -> bool {
    std::fs::read_to_string(hold_file(root, run))
        .ok()
        .and_then(|mark| {
            let (id, at) = mark.split_once('\n')?;
            (id == run.id).then(|| age_s(at)).flatten()
        })
        .is_some_and(|age| age <= HELD_FRESH_S)
}

/// Shows `run` as waiting for the owner with the question `comment`: `blocked`, with its first line as
/// the reason. `true` when that changed the run. A run stopped for its budget, or past its work, stays.
pub(crate) fn mark_waiting(store: &impl IssueStore, run: &Run, comment: i64) -> Result<bool, AppError> {
    let run = store.get_run(&run.id)?.unwrap_or_else(|| run.clone());
    if !matches!(
        run.state,
        RunState::Working | RunState::Stalled | RunState::Blocked
    ) || owner_wait_of(store, &run)?.is_some()
    {
        return Ok(false);
    }
    let reason = store
        .comments(&run.issue_id)?
        .iter()
        .find(|c| c.id == comment)
        .map(|c| klobuk_core::remind::first_line(&c.body));
    store.update_run(
        &run.id,
        &RunPatch {
            state: Some(RunState::Blocked),
            exit_reason: reason,
            ..RunPatch::default()
        },
    )?;
    store.append_event(&NewEvent {
        kind: OWNER_WAIT.into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some(LANE_ORCHESTRATOR.into()),
        payload: json!({ "comment_id": comment }),
    })?;
    Ok(true)
}

/// Extends the scope of `id` when `answer` grants the `SCOPE:` request `question`.
pub(crate) fn grant_scope(
    store: &impl IssueStore,
    id: &IssueId,
    question: &str,
    answer: &str,
) -> Result<(), AppError> {
    let Some(globs) = dialog_grant(question, answer) else {
        return Ok(());
    };
    let issue = store
        .get_issue(id)?
        .ok_or_else(|| AppError::not_found("issue of run"))?;
    let mut scope = issue.file_scope;
    for g in globs {
        if !scope.contains(&g) {
            scope.push(g);
        }
    }
    store.update_issue(
        id,
        &IssuePatch {
            file_scope: Some(scope),
            ..IssuePatch::default()
        },
    )?;
    Ok(())
}

/// The record of one AskUserQuestion call of `run`, by its `tool_use_id`: a newer call may be pending.
pub(crate) fn dialog_call(
    ctx: &Ctx,
    run: &Run,
    tool_use_id: &serde_json::Value,
) -> Result<Option<Event>, AppError> {
    Ok(events_of(ctx, &run.issue_id, &[DIALOG_ASKED])?
        .into_iter()
        .rev()
        .find(|e| e.run_id.as_ref() == Some(&run.id) && &e.payload["tool_use_id"] == tool_use_id))
}

/// The ids of the QUESTION comments recorded from a dialog of `id` that asked exactly `text`.
pub(crate) fn dialog_ids_asking(ctx: &Ctx, id: &IssueId, text: &str) -> Result<BTreeSet<i64>, AppError> {
    Ok(events_of(ctx, id, &[DIALOG_ASKED])?
        .iter()
        .flat_map(|e| e.payload["questions"].as_array().into_iter().flatten())
        .filter(|q| q["text"].as_str() == Some(text))
        .filter_map(|q| q["id"].as_i64())
        .collect())
}

/// The QUESTION comments klobuk held on `id` for exactly the question `ask`, oldest first.
pub(crate) fn held_ids_asking(
    ctx: &Ctx,
    id: &IssueId,
    ask: &serde_json::Value,
) -> Result<Vec<i64>, AppError> {
    Ok(events_of(ctx, id, &[DIALOG_ASKED])?
        .iter()
        .filter(|e| e.payload["mode"] == HELD)
        .flat_map(|e| e.payload["questions"].as_array().into_iter().flatten())
        .filter(|q| &q["ask"] == ask)
        .filter_map(|q| q["id"].as_i64())
        .collect())
}

/// The QUESTION comments the hook recorded from AskUserQuestion dialogs of `id`: the hook answers them.
pub(crate) fn dialog_ids(ctx: &Ctx, id: &IssueId) -> Result<BTreeSet<i64>, AppError> {
    Ok(events_of(ctx, id, &[DIALOG_ASKED])?
        .iter()
        .flat_map(|e| e.payload["questions"].as_array().cloned().unwrap_or_default())
        .filter_map(|q| q["id"].as_i64())
        .collect())
}

/// The newest comment that answers the BLOCKER or QUESTION `id` a stopped worker waits with: an ANSWER
/// to it, or (a BLOCKER) a later comment of the human.
fn reply_to_ask(comments: &[Comment], id: i64) -> Option<&Comment> {
    let blocker = comments
        .iter()
        .any(|c| c.id == id && c.kind == CommentType::Blocker);
    comments
        .iter()
        .filter(|c| {
            c.reply_to == Some(id) && c.kind == CommentType::Answer
                || blocker && c.id > id && c.author == LANE_HUMAN
        })
        .max_by_key(|c| c.id)
}

/// The newest answer to a BLOCKER or QUESTION of this run that its session has not got: not sent by
/// a reply, a dialog or an earlier pass, and not read by the worker in its inbox.
pub(super) fn undelivered_answer<'c>(
    store: &impl IssueStore,
    run: &Run,
    comments: &'c [Comment],
) -> Result<Option<&'c Comment>, AppError> {
    let author = format!("agent:{}", run.issue_id);
    let at = |t: &str| OffsetDateTime::parse(t, &Rfc3339).ok();
    let started = at(&run.started_at);
    let answers: Vec<&Comment> = comments
        .iter()
        .filter(|c| matches!(c.kind, CommentType::Blocker | CommentType::Question))
        .filter(|c| c.author == author && c.to_lane == LANE_HUMAN && at(&c.created_at) >= started)
        .filter_map(|ask| reply_to_ask(comments, ask.id))
        .collect();
    if answers.is_empty() {
        return Ok(None);
    }
    let unread: BTreeSet<i64> = store
        .inbox(run.issue_id.as_str(), true, false)?
        .iter()
        .map(|c| c.id)
        .collect();
    // a failed send is left to the owner; it must not stand in front of an older answer
    let sent: BTreeSet<i64> = events_in(store, &run.issue_id, &[ANSWER_SENT, ANSWER_UNSENT])?
        .iter()
        .filter_map(|e| e.payload["comment_id"].as_i64())
        .collect();
    Ok(answers
        .into_iter()
        .filter(|c| unread.contains(&c.id) && !sent.contains(&c.id))
        .max_by_key(|c| c.id))
}

/// The newest QUESTION or BLOCKER to the human still open on the issue, whoever wrote it and in whatever
/// attempt: `klobuk issue finish` refuses over such a question, and the owner is the one to move.
pub(super) fn open_to_owner(comments: &[Comment]) -> Option<&Comment> {
    let questions = crate::tui::snapshot::unanswered_questions(comments);
    comments
        .iter()
        .filter(|c| {
            questions.contains(&c.id)
                || c.kind == CommentType::Blocker
                    && c.to_lane == LANE_HUMAN
                    && c.resolved_at.is_none()
                    && !comments.iter().any(|a| a.id > c.id && a.author == LANE_HUMAN)
        })
        .max_by_key(|c| c.id)
}

/// Whether the owner has answered what the blocked or stalled `run` waits on and the loop sends the
/// answer by itself, so the next step is not the owner's: after a pause for the usage limits, say. An answer
/// that could not be sent is left to the owner.
pub(crate) fn answer_on_its_way(store: &impl IssueStore, run: &Run) -> Result<bool, AppError> {
    if !matches!(run.state, RunState::Blocked | RunState::Stalled)
        || run.exit_reason.as_deref() == Some(PERMISSION_PROMPT)
    {
        return Ok(false);
    }
    let comments = store.comments(&run.issue_id)?;
    let answers: Vec<i64> = match owner_wait_of(store, run)?.and_then(|id| reply_to_ask(&comments, id)) {
        Some(reply) => vec![reply.id],
        None => {
            let held = held_questions(store, run)?;
            if held.iter().any(|q| q.answer.is_none()) {
                return Ok(false);
            }
            if !held.is_empty() {
                held.iter().filter_map(|q| Some(q.answer.as_ref()?.id)).collect()
            } else if run.state == RunState::Stalled {
                let answer = undelivered_answer(store, run, &comments)?;
                answer.map(|c| c.id).into_iter().collect()
            } else {
                Vec::new()
            }
        }
    };
    let unsent = events_in(store, &run.issue_id, &[ANSWER_UNSENT])?
        .iter()
        .any(|e| {
            e.payload["comment_id"]
                .as_i64()
                .is_some_and(|c| answers.contains(&c))
        });
    Ok(!answers.is_empty() && !unsent)
}

pub(super) fn waiting_transition(run: &Run, question: &str) -> Transition {
    Transition {
        run_id: run.id.clone(),
        issue_id: run.issue_id.clone(),
        from: run.state,
        to: RunState::Blocked,
        detail: format!("waits for you: {}", klobuk_core::remind::first_line(question)),
    }
}

/// Lines of wrapped question text read after the `SCOPE:` line while looking for `because`.
const SCOPE_WRAP_LINES: usize = 3;

/// Splits a path list (`a, b` or `a b`) and strips the quotes a worker may put around each path.
fn split_globs(list: &str) -> Vec<String> {
    list.split(|c: char| c.is_whitespace() || c == ',')
        .map(|p| p.trim_matches(['`', '"', '\'']))
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// A glob a one-key grant may add: inside the repo (no `..`, no absolute path or drive) and not a
/// wildcard that covers everything. Anything wider is the operator's call through `klobuk issue scope add`.
fn grantable_glob(g: &str) -> bool {
    let absolute = g.starts_with(['/', '\\']) || g.as_bytes().get(1) == Some(&b':');
    let climbs = g.split(['/', '\\']).any(|part| part == "..");
    let everything = g.chars().all(|c| matches!(c, '*' | '/'));
    !absolute && !climbs && !everything
}

/// How a scope request starts, in the worker's QUESTION and on its dialog.
const SCOPE_MARK: &str = "SCOPE:";

/// The paths a recorded `SCOPE:` dialog grants when the human chose `label`; the same rule as a key
/// on the pane: the label is `Grant <the paths of the question>` and every path is grantable.
pub(crate) fn dialog_grant(question: &str, label: &str) -> Option<Vec<String>> {
    if !question.trim_start().starts_with(SCOPE_MARK) {
        return None;
    }
    scope_dialog_grant(&format!("{}\n1. {label}", question.replace('\n', " ")))
}

/// Whether `keys` answer a dialog: they pick an option (a digit, `y`, `n`) or confirm the highlighted
/// one (`enter`). `up`, `down` and `esc` move the cursor or dismiss, so the dialog is still waiting.
fn answers_dialog(keys: &[String]) -> bool {
    keys.iter().any(|k| {
        let k = k.to_ascii_lowercase();
        k == "enter" || k == "y" || k == "n" || (k.len() == 1 && k.starts_with(|c: char| c.is_ascii_digit()))
    })
}

/// Keys that only move the cursor or the tab: they neither answer nor dismiss the dialog, so the run
/// keeps waiting on it (`esc` dismisses, so it is not one of them).
fn moves_cursor_only(keys: &[String]) -> bool {
    !keys.is_empty()
        && keys.iter().all(|k| {
            matches!(
                k.to_ascii_lowercase().as_str(),
                "up" | "down" | "left" | "right" | "tab"
            )
        })
}

/// The pseudo-key that ends a tabbed dialog: [`Worker::keys`] waits until the pane shows the review page,
/// then presses Enter on `Submit answers`. A caller cannot know when the page has rendered, so it never
/// sends the Enter itself.
pub(crate) const SUBMIT_KEY: &str = "submit";

/// How long `submit` waits for the review page, and how often it looks.
pub(super) const SUBMIT_WAIT: Duration = Duration::from_secs(5);

const SUBMIT_POLL: Duration = Duration::from_millis(100);

/// The longest reply `reply` types into a dialog, in characters.
const TYPED_REPLY_MAX: usize = 300;

/// The key Herdr's `send-keys` takes for one typed character: the character itself (punctuation and
/// accented letters verified live), `space` for any blank.
fn key_for_char(c: char) -> String {
    if c.is_whitespace() {
        "space".to_string()
    } else {
        c.to_string()
    }
}

/// The option `plain` keys pick on the dialog shown: the digit's option, or the highlighted one for Enter.
fn chosen_option(screen: &str, plain: &[String]) -> Option<Opt> {
    let opts = options(screen);
    plain.iter().find_map(|k| match k.as_str() {
        "enter" => opts.iter().find(|o| o.cursor).cloned(),
        digit => digit
            .parse::<u32>()
            .ok()
            .and_then(|n| opts.iter().find(|o| o.n == n).cloned()),
    })
}

/// The body of the ANSWER that settles a question answered in the pane. A multi-question dialog's
/// answer is the review page (what each tab holds); the keys named are only the last ones, because the
/// earlier tabs were answered by earlier calls (each left an FYI note). Without a readable review page it
/// says exactly that instead of presenting the last keys as the whole answer.
fn answer_text(review: Option<&str>, sent: &str, tabbed: bool) -> String {
    let trail = review.map(review_trail).unwrap_or_default();
    if !trail.is_empty() {
        format!(
            "answered in the worker pane: {} (last keys: {sent})",
            trail.join("; ")
        )
    } else if tabbed {
        format!("answered in the worker pane: last keys: {sent} (the answer of each tab is in its FYI note)")
    } else {
        format!("answered in the worker pane: sent {sent}")
    }
}

/// The paths of a scope request in a BLOCKER body that quotes a worker's AskUserQuestion screen: the
/// question starts with `SCOPE: <path> because <reason>` (it may wrap onto the next lines) and option 1
/// reads `Grant <path>`. Only the dialog block counts: option 1 is the last `1.` line of the screen and
/// the question is the nearest `SCOPE:` line above it, so the worker's own record of the QUESTION (a
/// Bash call) or numbered prose higher up cannot confuse it. The dialog is worker-written text, so it
/// must agree with itself: the same paths in the question and in option 1, each of them grantable.
/// `None` otherwise (including a scope dialog whose first option is not the grant), so "1" never
/// extends a scope by accident.
pub(super) fn scope_dialog_grant(body: &str) -> Option<Vec<String>> {
    let lines: Vec<&str> = body.lines().collect();
    let option_at = option_one(&lines)?;
    let option = after_marker(lines[option_at]).strip_prefix("1.")?.trim_start();
    let mut paths = option.strip_prefix("Grant")?.trim_end();
    // a note after the paths, such as `(Recommended)`; the paths must still be the question's
    if let Some(at) = paths.rfind(" (").filter(|_| paths.ends_with(')')) {
        paths = &paths[..at];
    }
    let granted = split_globs(paths);
    let at = lines[..option_at].iter().rposition(|l| l.contains(SCOPE_MARK))?;
    let line = lines[at];
    let mut text = line[line.find(SCOPE_MARK)? + SCOPE_MARK.len()..]
        .trim()
        .to_string();
    for next in lines[at + 1..option_at].iter().take(SCOPE_WRAP_LINES) {
        let next = next.trim();
        if text.contains("because") || next.is_empty() || next.starts_with(|c: char| c.is_ascii_digit()) {
            break;
        }
        text.push(' ');
        text.push_str(next);
    }
    let (paths, _reason) = text.split_once("because")?;
    let globs = split_globs(paths);
    (!globs.is_empty() && globs == granted && globs.iter().all(|g| grantable_glob(g))).then_some(globs)
}

impl Worker<'_> {
    /// A reply to a worker whose hook waits is the ANSWER to every question still open: the hook takes
    /// it from the store, nothing is typed. `false` when no hook of `run` waits for an answer.
    pub(super) fn answer_held(&self, run: &Run, text: &str) -> Result<bool, AppError> {
        if !is_held(&self.ctx.root, run) {
            return Ok(false);
        }
        let held = held_questions(&self.ctx.store, run)?;
        let open: Vec<i64> = held.iter().filter(|q| q.answer.is_none()).map(|q| q.id).collect();
        for id in &open {
            // not noted as sent: the hook does that, or the loop types it when the hook is gone
            self.add_answer(run, *id, text)?;
        }
        Ok(!open.is_empty())
    }

    /// Nothing is typed into a session whose hook waits for answers: they go through the store.
    pub(super) fn refuse_while_held(&self, run: &Run) -> Result<(), AppError> {
        if !is_held(&self.ctx.root, run) {
            return Ok(());
        }
        let ids: Vec<String> = held_questions(&self.ctx.store, run)?
            .iter()
            .filter(|q| q.answer.is_none())
            .map(|q| format!("#{}", q.id))
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        Err(AppError::conflict(format!(
            "not delivered: the worker of {id} waits for your answer to {ids}; answer with `a` in the TUI or \
             `klobuk issue comment {id} --type ANSWER --reply-to <n> --body \"...\"`",
            id = run.issue_id,
            ids = ids.join(", ")
        )))
    }

    /// The newest QUESTION to the human on `issue` that nobody has answered: the one whose dialog is on
    /// the worker's screen. Read before a reply or keys go out, because a scope grant answers its own
    /// `SCOPE:` QUESTION on the way and an older open question must not then look like the newest.
    pub(super) fn newest_open_question(&self, issue: &IssueId) -> Result<Option<Comment>, AppError> {
        let comments = self.ctx.store.comments(issue)?;
        let open = crate::tui::snapshot::unanswered_questions(&comments);
        Ok(comments
            .into_iter()
            .filter(|c| open.contains(&c.id))
            .max_by_key(|c| c.id))
    }

    /// A human answer has reached a worker that waited on the human (`blocked` or `stalled`): settle
    /// what announced the wait, so the Inbox, the Now view and `klobuk issue finish` all see it answered.
    /// - `asked`, the QUESTION on the screen, gets an ANSWER (`reply_to`; the store sets `resolved_at`).
    ///   A `SCOPE:` request is left alone: `klobuk issue scope add` answers a grant, and a refusal keeps
    ///   the QUESTION open for the worker (pinned by the `run keys` CLI tests).
    /// - The issue's comments to the human are marked read: the BLOCKER with the screen capture and
    ///   the QUESTION. The cursor is per issue, so a newer unread comment of the same issue goes with them.
    ///
    /// A run in any other state, or text sent to a worker that did not wait, settles nothing.
    pub(super) fn settle_answer(
        &self,
        run: &Run,
        asked: Option<&Comment>,
        waiting: Option<i64>,
        answer: &str,
    ) -> Result<(), AppError> {
        if waiting.is_none() && !matches!(run.state, RunState::Blocked | RunState::Stalled) {
            return Ok(());
        }
        let scope = |q: &Comment| q.body.trim_start().starts_with(SCOPE_MARK);
        // while its dialog is open the hook records the answer: exactly one ANSWER per question
        let hooked = match waiting {
            Some(_) => BTreeSet::new(),
            None => dialog_ids(self.ctx, &run.issue_id)?,
        };
        match waiting {
            // a stopped worker waits with one comment: the reply answers that one and no other
            Some(id) => {
                let comments = self.ctx.store.comments(&run.issue_id)?;
                if !comments
                    .iter()
                    .any(|c| c.kind == CommentType::Answer && c.reply_to == Some(id))
                {
                    self.answer_comment(run, id, answer)?;
                }
            }
            None => {
                if let Some(q) = asked.filter(|q| !scope(q) && !hooked.contains(&q.id)) {
                    self.answer_comment(run, q.id, answer)?;
                }
            }
        }
        // the reply to such a wait is what the worker is told about every question the hook gave up on
        // and nobody answered; an answer given before was not typed, so the loop still sends it
        let held = held_questions(&self.ctx.store, run)?;
        if waiting.is_some_and(|id| held.iter().any(|q| q.id == id)) {
            for q in held.iter().filter(|q| q.answer.is_none()) {
                // the arm above may have answered it already
                let comments = self.ctx.store.comments(&run.issue_id)?;
                if answer_of(&comments, q.id).is_none() {
                    self.answer_comment(run, q.id, answer)?;
                }
            }
        }
        self.ctx.store.mark_read(LANE_HUMAN, &run.issue_id)?;
        self.ctx.store.resolve_blockers(&run.issue_id)?;
        Ok(())
    }

    /// Sends keys to the worker's pane. When the run waits on a `SCOPE:` dialog and the key picks its
    /// first option (`Grant <path>`: the key `1`, or Enter while the cursor is on that option), the scope
    /// is extended first with the code of `klobuk issue scope add` (which also answers the `SCOPE:`
    /// QUESTION), so the worker's hook lets the file through the moment the dialog closes. Any other
    /// key, or a dialog that is not a scope request, only sends the keys.
    ///
    /// Keys that choose an option or confirm one ([`answers_dialog`]) also settle the wait like a typed
    /// [`Worker::reply`] does; `up`, `down` and `esc` only move the cursor, so the question stays open.
    ///
    /// A dialog with several questions (tabs) is answered one digit at a time, and a digit on a tab is
    /// not the answer yet: the question stays open and the run stays blocked until the review page is
    /// submitted. The trailing pseudo-key [`SUBMIT_KEY`] does that: it waits for the review page, presses
    /// Enter on `Submit answers` and settles the question with the review page (every question and the
    /// option picked for it) in the ANSWER, so the dossier shows the whole answer. `submit` is checked
    /// against the pane before any key goes out: on the last question tab the plain keys are sent, on the
    /// review page they are dropped (a digit there picks Submit/Cancel), anywhere else it is refused.
    pub fn keys(&self, id: &IssueId, keys: &[String]) -> Result<Run, AppError> {
        self.keys_with(id, keys, SUBMIT_WAIT)
    }

    /// [`Worker::keys`] with the wait for the review page given, so a test need not sit through it.
    pub(super) fn keys_with(&self, id: &IssueId, keys: &[String], wait: Duration) -> Result<Run, AppError> {
        let run = self.run_for(id)?;
        self.refuse_while_held(&run)?;
        let h = Self::handle(&run)?;
        let asked = self.newest_open_question(&run.issue_id)?;
        // only a wait the loop has marked: a stray key on an idle pane answers nothing
        let mut waiting = owner_wait_of(&self.ctx.store, &run)?;
        // a key for a prompt of the pane is no answer to a question klobuk holds, seen by the loop or not
        if waiting
            .is_some_and(|w| held_questions(&self.ctx.store, &run).is_ok_and(|h| h.iter().any(|q| q.id == w)))
            && self.rt.info(&h).is_ok_and(|a| a.state == AgentState::Blocked)
        {
            waiting = None;
        }
        if let Some(globs) = self.granted_scope(&run, &h, keys)? {
            crate::commands::issue::scope(
                self.ctx,
                &crate::cli::ScopeCmd::Add {
                    id: run.issue_id.clone(),
                    globs,
                },
            )?;
        }
        let (plain, submit) = match keys.split_last() {
            Some((k, rest)) if k.eq_ignore_ascii_case(SUBMIT_KEY) => (rest, true),
            _ => (keys, false),
        };
        let answering = submit || answers_dialog(plain);
        // Where the dialog stands before the keys go out: a digit on a tab, or Enter on the review page.
        let before = if answering {
            self.pane_in_any_state(&h).unwrap_or_default()
        } else {
            String::new()
        };
        let step = dialog_step(&before);
        // `submit` is only sound on the last question tab (its digit answers it, the review page comes
        // after) or on the review page itself (the digit would land on `1. Submit / 2. Cancel`, so no
        // plain key goes out and Enter is pressed on `Submit answers` alone). Anywhere else a key would
        // answer the wrong thing, so nothing is sent.
        let plain: &[String] = if submit {
            match &step {
                DialogStep::Question { tabs, answered, .. } if answered + 1 == tabs.len() => plain,
                DialogStep::Review { .. } => &[],
                _ => {
                    return Err(AppError::conflict(
                        "`submit` needs the pane on the last question of a multi-question dialog \
                         or on its review page; no key was sent",
                    ))
                }
            }
        } else {
            plain
        };
        if !plain.is_empty() {
            let ks: Vec<&str> = plain.iter().map(String::as_str).collect();
            self.rt.send_keys(&h, &ks).map_err(rt_err)?;
        }
        // Every tab's key is noted when it goes out: the final ANSWER only knows the last keys, and the
        // review page may not parse (a reworded heading), so it cannot be the only record.
        if let (DialogStep::Question { tabs, index, .. }, true) = (&step, answering) {
            let sent = plain.join(" ");
            let picked = chosen_option(&before, plain);
            // The digit of a free-text option only puts the cursor in its field: no answer yet.
            if !picked.as_ref().is_some_and(is_free_text) {
                let what = match picked {
                    Some(o) => format!("sent {sent} ({})", o.text),
                    None => format!("sent {sent}"),
                };
                self.note_tab(&run, tabs, *index, &what)?;
            }
        }
        // On the review page only `Submit answers` sends the answers; any other pick (`Cancel`) makes
        // Claude Code throw them away, so the review trail must not be recorded as the human's answer.
        let on_review = matches!(step, DialogStep::Review { .. });
        let picked_on_review = on_review.then(|| chosen_option(&before, plain)).flatten();
        // `submit` means the keys answered the last tab and the review page comes after them
        let cancelled = !submit
            && picked_on_review
                .as_ref()
                .is_some_and(|o| !o.text.starts_with("Submit answers"));
        let mut review = (on_review && !cancelled).then_some(before);
        // a cursor move leaves the dialog open: the run stays blocked and the question open, or the next
        // call (`enter`, `submit`, a typed reply) would find a working run and settle nothing
        if !submit && moves_cursor_only(plain) {
            return Ok(run);
        }
        if submit {
            review = Some(self.submit_review(&h, wait)?);
        } else if matches!(step, DialogStep::Question { .. } | DialogStep::Unmarked) {
            // the hook records the answers when the dialog returns
            return Ok(run);
        }
        if answering {
            let sent: Vec<&str> = plain
                .iter()
                .map(String::as_str)
                .chain(submit.then_some("enter"))
                .collect();
            let tabbed = submit || !matches!(step, DialogStep::Single);
            let how = if cancelled {
                format!("cancelled the dialog in the worker pane: sent {}", sent.join(" "))
            } else {
                answer_text(review.as_deref(), &sent.join(" "), tabbed)
            };
            self.settle_answer(&run, asked.as_ref(), waiting, &how)?;
        }
        self.unblock(&run)
    }

    /// An FYI note on the issue for one answered tab (`dialog tab 1 of 2 (First): sent 1 (A)`), so the
    /// dossier shows what the human chose per tab, not only the last keys.
    fn note_tab(&self, run: &Run, tabs: &[Tab], index: usize, what: &str) -> Result<(), AppError> {
        let label = tabs.get(index).map_or("", |t| t.label.as_str());
        self.ctx.store.add_comment(&NewComment {
            issue_id: run.issue_id.clone(),
            // not the human: the human's inbox lists every comment `human` wrote, so their own note
            // would count as unread for them
            author: LANE_ORCHESTRATOR.to_string(),
            kind: CommentType::Fyi,
            to_lane: run.issue_id.to_string(),
            body: format!("dialog tab {} of {} ({label}): {what}", index + 1, tabs.len()),
            reply_to: None,
        })?;
        Ok(())
    }

    /// A typed reply on a question tab of a multi-question dialog. `agent prompt` is refused while the
    /// agent is blocked on a dialog, and the reply would end the wait with tab 2 and the review page
    /// still open, so the text goes into the tab's own free-text option as keys instead: the option's
    /// digit (unless the cursor is already on it, where a digit would be typed into the field), one key
    /// per character, then Enter. A tab that is not the last stays open for the walk (the question is
    /// not settled); the last one goes on to the Submit step like `keys ... submit` and settles the
    /// question. `None` when the pane shows no such dialog: the plain reply applies.
    pub(super) fn reply_on_tab(
        &self,
        run: &Run,
        asked: Option<&Comment>,
        waiting: Option<i64>,
        text: &str,
        wait: Duration,
    ) -> Result<Option<Run>, AppError> {
        if !matches!(run.state, RunState::Blocked | RunState::Stalled) {
            return Ok(None);
        }
        let Ok(h) = Self::handle(run) else {
            return Ok(None);
        };
        let before = self.pane_in_any_state(&h).unwrap_or_default();
        let DialogStep::Question {
            tabs,
            index,
            answered,
        } = dialog_step(&before)
        else {
            return Ok(None);
        };
        let opts = options(&before);
        let Some(field) = free_text_field(&opts) else {
            return Err(AppError::conflict(
                "this question has no free-text option to type into; answer it with `klobuk run keys`",
            ));
        };
        // shortcut: one send-keys call carries the whole text, so a very long reply meets the command
        // line limit; upgrade when replies of more than a paragraph are wanted (chunk the call).
        if text.chars().count() > TYPED_REPLY_MAX {
            return Err(AppError::conflict(format!(
                "a reply typed into a dialog is at most {TYPED_REPLY_MAX} characters"
            )));
        }
        let mut keys: Vec<String> = Vec::new();
        if !field.cursor {
            keys.push(field.n.to_string());
        }
        keys.extend(text.chars().map(key_for_char));
        keys.push("enter".into());
        let ks: Vec<&str> = keys.iter().map(String::as_str).collect();
        self.rt.send_keys(&h, &ks).map_err(rt_err)?;
        self.note_tab(run, &tabs, index, &format!("typed \"{text}\""))?;
        if answered + 1 != tabs.len() {
            return Ok(Some(run.clone()));
        }
        let review = self.submit_review(&h, wait)?;
        let how = answer_text(Some(&review), "a typed reply, enter", true);
        self.settle_answer(run, asked, waiting, &how)?;
        self.unblock(run).map(Some)
    }

    /// Waits up to `wait` for the review page of a multi-question dialog, presses Enter on its first
    /// option (`Submit answers`) and returns the page that was submitted. Enter is refused while the
    /// cursor is not on that option: it would pick `Cancel` and throw the answers away.
    pub(super) fn submit_review(&self, h: &AgentHandle, wait: Duration) -> Result<String, AppError> {
        let deadline = Instant::now() + wait;
        loop {
            let screen = self.pane_in_any_state(h).unwrap_or_default();
            if matches!(dialog_step(&screen), DialogStep::Review { .. }) {
                if !first_option_has_cursor(&screen) {
                    return Err(AppError::conflict(
                        "the review page is open but its cursor is not on `Submit answers`; Enter was not sent",
                    ));
                }
                self.rt.send_keys(h, &["enter"]).map_err(rt_err)?;
                return Ok(screen);
            }
            if Instant::now() >= deadline {
                return Err(AppError::conflict(
                    "the pane did not show the review page (`Submit answers`) in time; the answers were not submitted",
                ));
            }
            thread::sleep(SUBMIT_POLL);
        }
    }

    /// The paths a `SCOPE:` dialog asks for when `keys` answers it with the grant and the run is blocked
    /// on that dialog. The dialog is read from the newest BLOCKER the orchestrator posted for the run: a
    /// comment by anyone else could be a worker faking a dialog to get a grant for the human's next key.
    /// "1" picks the grant by itself. Enter picks whatever is highlighted, and the BLOCKER is only a
    /// snapshot (the human may have moved the cursor with Down since), so the live pane must show the
    /// same dialog with the cursor on option 1; a pane that cannot be read or shows anything else is
    /// "not a grant".
    fn granted_scope(
        &self,
        run: &Run,
        h: &AgentHandle,
        keys: &[String],
    ) -> Result<Option<Vec<String>>, AppError> {
        let enter = keys == ["enter"];
        if run.state != RunState::Blocked || !(enter || keys == ["1"]) {
            return Ok(None);
        }
        let comments = self.ctx.store.comments(&run.issue_id)?;
        let hooked = dialog_ids(self.ctx, &run.issue_id)?;
        if self
            .newest_open_question(&run.issue_id)?
            .is_some_and(|q| hooked.contains(&q.id))
        {
            return Ok(None);
        }
        let Some(globs) = comments
            .iter()
            .rev()
            .find(|c| c.kind == CommentType::Blocker)
            .filter(|c| c.author == LANE_ORCHESTRATOR)
            .and_then(|c| scope_dialog_grant(&c.body))
        else {
            return Ok(None);
        };
        if enter {
            let live = tail(
                &self.pane_in_any_state(h).unwrap_or_default(),
                BLOCKER_SCREEN_LINES,
            );
            if scope_dialog_grant(&live).as_ref() != Some(&globs) || !first_option_has_cursor(&live) {
                return Ok(None);
            }
        }
        Ok(Some(globs))
    }

    /// The questions of a hook that gave up (`question_wait_minutes`) or is gone: the run waits, also
    /// while the worker still commits, and once all are answered and its turn has ended the answers are
    /// typed into the session. `Some` when this decides the run for this pass.
    pub(super) fn held_answers(
        &self,
        run: &Run,
        issue: &Issue,
        agent: Option<&AgentInfo>,
    ) -> Result<Option<Option<Transition>>, AppError> {
        if issue.status != Status::InProgress
            || !matches!(
                run.state,
                RunState::Working | RunState::Stalled | RunState::Blocked
            )
        {
            return Ok(None);
        }
        let held = held_questions(&self.ctx.store, run)?;
        if held.is_empty() {
            return Ok(None);
        }
        // a command of the worker that still commits can ask for permission
        if agent.is_some_and(|a| a.state == AgentState::Blocked) {
            if run.state == RunState::Blocked && run.exit_reason.as_deref() == Some(PERMISSION_PROMPT) {
                return Ok(Some(None));
            }
            // ends the wait for the owner: a key sent now answers the prompt, not a question
            self.set_state(run, RunState::Working, None)?;
            let handle = Self::handle(run)?;
            let reason = Some(PERMISSION_PROMPT.to_string());
            return Ok(Some(Some(self.report_prompt(run, &handle, reason)?)));
        }
        if let Some(open) = held.iter().rev().find(|q| q.answer.is_none()) {
            let changed = mark_waiting(&self.ctx.store, run, open.id)?;
            return Ok(Some(changed.then(|| waiting_transition(run, &open.text))));
        }
        if !agent.is_some_and(|a| matches!(a.state, AgentState::Idle | AgentState::Done)) {
            let working = agent.is_some_and(|a| a.state == AgentState::Working);
            if !(working && run.state == RunState::Blocked) {
                return Ok(Some(None));
            }
            // every question is answered: the run waits for the end of the turn, not for the owner
            self.set_state(run, RunState::Working, Some("the worker went on".into()))?;
            return Ok(Some(Some(Transition {
                run_id: run.id.clone(),
                issue_id: run.issue_id.clone(),
                from: run.state,
                to: RunState::Working,
                detail: "the worker goes on".into(),
            })));
        }
        let mut parts = Vec::new();
        let mut ids = Vec::new();
        for q in &held {
            let Some(a) = &q.answer else { continue };
            grant_scope(&self.ctx.store, &run.issue_id, &q.text, &a.body)?;
            let line = |s: &str| s.lines().collect::<Vec<_>>().join(" ");
            parts.push(format!("`{}` -> {}", line(&q.text), line(&a.body)));
            ids.push(a.id);
        }
        let text = format!("The owner answered on {}: {}", run.issue_id, parts.join("; "));
        Ok(Some(self.send_answers(run, &ids, &text)?.then(|| Transition {
            run_id: run.id.clone(),
            issue_id: run.issue_id.clone(),
            from: run.state,
            to: RunState::Working,
            detail: "the answer was sent to the worker".into(),
        })))
    }

    /// A worker that ended its turn with an open BLOCKER or QUESTION to the human waits for the owner:
    /// the run is `blocked` with the first line of the comment as the reason, until the worker goes on or
    /// the comment is answered. `Some` when this decides the run for this pass.
    pub(super) fn owner_wait(
        &self,
        run: &Run,
        issue: &Issue,
        agent: Option<&AgentInfo>,
    ) -> Result<Option<Option<Transition>>, AppError> {
        let Some(agent) = agent else {
            return Ok(None);
        };
        let waiting = owner_wait_of(&self.ctx.store, run)?;
        let idle = matches!(agent.state, AgentState::Idle | AgentState::Done);
        let may_enter = idle
            && issue.status == Status::InProgress
            && matches!(
                run.state,
                RunState::Working | RunState::Stalled | RunState::Blocked
            );
        if waiting.is_none() && !may_enter {
            return Ok(None);
        }
        let comments = self.ctx.store.comments(&run.issue_id)?;
        let ask = owner_ask(run, &comments);
        let transition = |to: RunState, detail: String| Transition {
            run_id: run.id.clone(),
            issue_id: run.issue_id.clone(),
            from: run.state,
            to,
            detail,
        };
        if let Some(id) = waiting {
            // a turn that starts by itself (a background command ended) proves no answer: the comment
            // stays open, and the run waits again when the turn ends
            if matches!(agent.state, AgentState::Working | AgentState::Blocked) {
                self.set_state(run, RunState::Working, Some("the worker went on".into()))?;
                let detail = "the worker goes on".to_string();
                return Ok(Some(Some(transition(RunState::Working, detail))));
            }
            let Some(reply) = reply_to_ask(&comments, id) else {
                return Ok(Some(None));
            };
            return Ok(Some(self.send_answer(run, reply)?.then(|| {
                transition(RunState::Working, "the answer was sent to the worker".into())
            })));
        }
        // an answer given between the end of the turn and this look; a send that is held or failed
        // leaves the run to the rest of the pass
        if let Some(reply) = undelivered_answer(&self.ctx.store, run, &comments)? {
            if self.send_answer(run, reply)? {
                let detail = "the answer was sent to the worker".to_string();
                return Ok(Some(Some(transition(RunState::Working, detail))));
            }
        }
        let Some(ask) = ask else {
            return Ok(None);
        };
        // a turn that ended on an API error is not a worker that stopped to wait
        let screen = self
            .rt
            .read(&Self::handle(run)?, API_PANE_LINES)
            .unwrap_or_default();
        if api_error_ending(&screen).is_some() {
            return Ok(None);
        }
        let mut reason = klobuk_core::remind::first_line(&ask.body);
        // the turn has ended, so no dialog is open: every recorded question still open got no choice
        let open = crate::tui::snapshot::unanswered_questions(&comments);
        let left: Vec<i64> = dialog_ids(self.ctx, &run.issue_id)?
            .into_iter()
            .filter(|id| open.contains(id))
            .collect();
        if left.contains(&ask.id) {
            reason = format!("dialog closed without a choice: {reason}");
        }
        // the Interrupt hook may have recorded the close already
        if !left.is_empty() && dialog_record(&self.ctx.store, run)? != DialogRecord::Cancelled {
            self.ctx.store.append_event(&NewEvent {
                kind: DIALOG_CLOSED.into(),
                issue_id: Some(run.issue_id.clone()),
                run_id: Some(run.id.clone()),
                actor: Some(LANE_ORCHESTRATOR.into()),
                payload: json!({ "ids": left }),
            })?;
        }
        self.set_state(run, RunState::Blocked, Some(reason.clone()))?;
        self.ctx.store.append_event(&NewEvent {
            kind: OWNER_WAIT.into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some(LANE_ORCHESTRATOR.into()),
            payload: json!({ "comment_id": ask.id }),
        })?;
        Ok(Some(Some(transition(
            RunState::Blocked,
            format!("waits for you: {reason}"),
        ))))
    }

    /// Types an answer the owner posted as a comment into the pane of the stopped worker and resumes
    /// the run. `false` keeps the run waiting: the usage limits hold the prompt, or it could not be
    /// sent (said once in a BLOCKER, then left to `klobuk run reply`).
    pub(super) fn send_answer(&self, run: &Run, reply: &Comment) -> Result<bool, AppError> {
        let body = reply.body.lines().collect::<Vec<_>>().join(" ");
        let text = format!("The owner answered on {}: {body}", run.issue_id);
        self.send_answers(run, &[reply.id], &text)
    }

    /// [`Worker::send_answer`] for the answers `ids`, all in the one prompt `text`.
    fn send_answers(&self, run: &Run, ids: &[i64], text: &str) -> Result<bool, AppError> {
        if events_of(self.ctx, &run.issue_id, &[ANSWER_UNSENT])?
            .iter()
            .any(|e| e.payload["comment_id"].as_i64().is_some_and(|c| ids.contains(&c)))
        {
            return Ok(false);
        }
        // the answer is sent only once the turn is over, so from here on the run just waits
        if self.ctx.pause().is_some() {
            self.note_turn_held(run)?;
            return Ok(false);
        }
        if let Err(e) = self.deliver(run, &Self::handle(run)?, text) {
            let blocker = self.blocker(
                run,
                format!(
                    "The answer on {id} could not be sent to the worker: {error}. Send it with \
                     `klobuk run reply {id} \"<text>\"`.",
                    id = run.issue_id,
                    error = e.message
                ),
            )?;
            for id in ids {
                self.run_event(
                    ANSWER_UNSENT,
                    run,
                    json!({ "comment_id": id, "blocker": blocker }),
                )?;
            }
            return Ok(false);
        }
        for id in ids {
            self.note_sent(run, *id)?;
        }
        self.ctx.store.mark_read(LANE_HUMAN, &run.issue_id)?;
        self.set_state(
            run,
            RunState::Working,
            Some("resumed after the owner answered".into()),
        )?;
        self.ctx.store.resolve_blockers(&run.issue_id)?;
        Ok(true)
    }

    /// Records, once a turn, that the loop holds back what `run` waits for.
    pub(super) fn note_turn_held(&self, run: &Run) -> Result<(), AppError> {
        if !turn_waits(self.ctx, run, &[TURN_HELD, ANSWER_SENT])? {
            self.run_event(TURN_HELD, run, json!({ "tool_calls": run.tool_calls }))?;
        }
        Ok(())
    }

    fn note_sent(&self, run: &Run, comment: i64) -> Result<(), AppError> {
        self.ctx.store.append_event(&NewEvent {
            kind: ANSWER_SENT.into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some(LANE_ORCHESTRATOR.into()),
            payload: json!({ "comment_id": comment }),
        })?;
        Ok(())
    }

    /// Records the ANSWER of a reply that has gone to the session.
    fn answer_comment(&self, run: &Run, id: i64, body: &str) -> Result<(), AppError> {
        let answer = self.add_answer(run, id, body)?;
        self.note_sent(run, answer.id)
    }

    fn add_answer(&self, run: &Run, id: i64, body: &str) -> Result<Comment, AppError> {
        Ok(self.ctx.store.add_comment(&NewComment {
            issue_id: run.issue_id.clone(),
            author: LANE_HUMAN.to_string(),
            kind: CommentType::Answer,
            to_lane: run.issue_id.to_string(),
            body: body.to_string(),
            reply_to: Some(id),
        })?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::tests::*;
    use klobuk_runtime::FakeRuntime;

    fn blocker_with(screen: &str) -> String {
        format!("Worker for asf-1 is waiting for input.\n\nScreen:\n```\n{screen}\n```\nAnswer with `klobuk run keys asf-1 y`.")
    }

    #[test]
    fn scope_dialog_grant_reads_the_paths_of_a_dialog_whose_first_option_is_the_grant() {
        let one = blocker_with(" ☐ Scope\nSCOPE: Cargo.toml because a new dependency is needed\n ❯ 1. Grant Cargo.toml\n   2. Refuse");
        assert_eq!(scope_dialog_grant(&one), Some(vec!["Cargo.toml".to_string()]));
        let many = blocker_with(
            "SCOPE: `src/a.rs`, \"src/b/**\" because x\n  1. Grant src/a.rs, src/b/**\n  2. Refuse",
        );
        assert_eq!(
            scope_dialog_grant(&many),
            Some(vec!["src/a.rs".to_string(), "src/b/**".to_string()])
        );
    }

    #[test]
    fn scope_dialog_grant_joins_a_wrapped_question() {
        let wrapped = blocker_with("SCOPE: crates/klobuk/tests/cli_run.rs\nbecause the flow test lives there\n 1. Grant crates/klobuk/tests/cli_run.rs\n 2. Refuse");
        assert_eq!(
            scope_dialog_grant(&wrapped),
            Some(vec!["crates/klobuk/tests/cli_run.rs".to_string()])
        );
    }

    #[test]
    fn scope_dialog_grant_refuses_anything_that_is_not_a_grant_first_scope_dialog() {
        // a permission prompt
        assert_eq!(
            scope_dialog_grant(&blocker_with("Allow Bash(rm -rf target)?\n 1. Yes\n 2. No")),
            None
        );
        // a scope question whose option 1 is not the grant
        assert_eq!(
            scope_dialog_grant(&blocker_with(
                "SCOPE: Cargo.toml because x\n 1. Refuse\n 2. Grant Cargo.toml"
            )),
            None
        );
        // no reason, so no way to tell where the paths end
        assert_eq!(
            scope_dialog_grant(&blocker_with(
                "SCOPE: Cargo.toml\n\n 1. Grant Cargo.toml\n 2. Refuse"
            )),
            None
        );
        // no path at all
        assert_eq!(
            scope_dialog_grant(&blocker_with("SCOPE: because x\n 1. Grant\n 2. Refuse")),
            None
        );
    }

    #[test]
    fn scope_dialog_grant_reads_the_dialog_block_below_the_workers_own_scope_text() {
        // the worker's QUESTION record (a Bash call) and a numbered line of its prose sit above the dialog
        let screen = "● Bash(klobuk issue comment asf-1 --body \"SCOPE: Cargo.toml because x\")\n  1. Ask for it\n  2. Wait\n \
                      ☐ Scope\nSCOPE: Cargo.toml because x\n ❯ 1. Grant Cargo.toml\n   2. Refuse";
        assert_eq!(
            scope_dialog_grant(&blocker_with(screen)),
            Some(vec!["Cargo.toml".to_string()])
        );
        // the paths of the dialog still have to match its own option, not the record above it
        let disagree =
            "SCOPE: a.rs because x\n ☐ Scope\nSCOPE: b.rs because x\n ❯ 1. Grant a.rs\n   2. Refuse";
        assert_eq!(scope_dialog_grant(&blocker_with(disagree)), None);
        // an older dialog above a screen whose newest option 1 is no grant
        let newer = "SCOPE: a.rs because x\n 1. Grant a.rs\n 2. Refuse\nAllow Bash(ls)?\n ❯ 1. Yes\n   2. No";
        assert_eq!(scope_dialog_grant(&blocker_with(newer)), None);
    }

    #[test]
    fn scope_dialog_grant_refuses_a_dialog_that_disagrees_with_itself_or_asks_too_much() {
        // the question says one thing, option 1 (what the human reads) another
        assert_eq!(
            scope_dialog_grant(&blocker_with(
                "SCOPE: ** because x\n 1. Grant Cargo.toml\n 2. Refuse"
            )),
            None
        );
        // the nearest question above option 1 is the one that counts
        assert_eq!(
            scope_dialog_grant(&blocker_with(
                "SCOPE: a.rs because x\nSCOPE: ** because y\n 1. Grant a.rs\n 2. Refuse"
            )),
            None
        );
        // the newest option 1 is the dialog's, an older one with other paths does not help
        assert_eq!(
            scope_dialog_grant(&blocker_with(
                "SCOPE: a.rs because x\n 1. Grant a.rs\n 1. Grant b.rs"
            )),
            None
        );
        // paths that leave the repo or cover all of it are for `klobuk issue scope add`
        for wide in [
            "**",
            "*",
            "**/*",
            "../x.rs",
            "src/../../x",
            "/etc/passwd",
            "C:/x",
            "\\\\srv\\x",
        ] {
            let screen = format!("SCOPE: {wide} because x\n 1. Grant {wide}\n 2. Refuse");
            assert_eq!(scope_dialog_grant(&blocker_with(&screen)), None, "{wide}");
        }
        // a narrow glob is fine
        assert_eq!(
            scope_dialog_grant(&blocker_with(
                "SCOPE: src/**/*.rs because x\n 1. Grant src/**/*.rs"
            )),
            Some(vec!["src/**/*.rs".to_string()])
        );
    }

    /// What a blocked worker leaves for the human: the orchestrator's BLOCKER with the screen, and the
    /// worker's own QUESTION for the record.
    fn announce(fx: &Fx, question: &str) -> (Comment, Comment) {
        let blocker = say(
            fx,
            LANE_ORCHESTRATOR,
            CommentType::Blocker,
            &blocker_with(" ❯ 1. Yes\n   2. No"),
        );
        let q = say(fx, "agent:asf-1", CommentType::Question, question);
        (blocker, q)
    }

    fn unread(fx: &Fx) -> Vec<i64> {
        let inbox = fx.ctx.store.inbox(LANE_HUMAN, true, false).unwrap();
        inbox.iter().map(|c| c.id).collect()
    }

    #[test]
    fn a_blocker_the_run_waits_on_survives_a_turn_that_starts_by_itself() {
        use klobuk_core::remind::WaitKind;
        let fx = fixture();
        parked(&fx, "idle");
        let asked = say(&fx, LANE_ORCHESTRATOR, CommentType::Blocker, "Which drink?");
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Blocked);
        agent_is(&fx, "working");
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Working);
        assert_eq!(comment_by_id(&fx, asked.id).resolved_at, None);
        agent_is(&fx, "idle");
        tick_watch(&fx);
        assert!(listed(&fx).contains(&WaitKind::RunBlocked), "{:?}", listed(&fx));
    }

    #[test]
    fn a_dialog_key_marks_the_announcing_comments_read_and_resolves_the_question() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        let (blocker, q) = announce(&fx, "Keep the alias?");
        assert_eq!(unread(&fx), [blocker.id, q.id]);

        worker(&fx).keys(&fx.issue.id, &["1".to_string()]).unwrap();

        assert!(unread(&fx).is_empty(), "nothing is left for the human");
        assert!(comment_by_id(&fx, q.id).resolved_at.is_some());
        let answer = fx.ctx.store.comments(&fx.issue.id).unwrap().pop().unwrap();
        assert_eq!(
            (answer.kind, answer.author.as_str(), answer.reply_to),
            (CommentType::Answer, LANE_HUMAN, Some(q.id))
        );
        assert_eq!(answer.to_lane, fx.issue.id.to_string());
        assert!(answer.body.contains('1'), "{}", answer.body);
        assert_eq!(
            fx.ctx.store.get_run(&fx.run.id).unwrap().unwrap().state,
            RunState::Working
        );
    }

    #[test]
    fn a_typed_reply_settles_the_same_way_and_is_the_answer() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        let (_, q) = announce(&fx, "Keep the alias?");

        worker(&fx).reply(&fx.issue.id, "yes, keep it").unwrap();

        assert!(unread(&fx).is_empty());
        let answer = fx.ctx.store.comments(&fx.issue.id).unwrap().pop().unwrap();
        assert_eq!(
            (answer.reply_to, answer.body.as_str()),
            (Some(q.id), "yes, keep it")
        );
    }

    #[test]
    fn a_blocker_without_a_question_is_still_marked_read() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        let blocker = say(
            &fx,
            LANE_ORCHESTRATOR,
            CommentType::Blocker,
            &blocker_with(" ❯ 1. Yes"),
        );

        worker(&fx).keys(&fx.issue.id, &["enter".to_string()]).unwrap();

        assert!(!unread(&fx).contains(&blocker.id));
        let comments = fx.ctx.store.comments(&fx.issue.id).unwrap();
        assert!(
            comments.iter().all(|c| c.kind != CommentType::Answer),
            "no question, so no ANSWER is invented"
        );
    }

    #[test]
    fn keys_that_only_move_the_cursor_answer_nothing() {
        for keys in [vec!["down"], vec!["up", "down"], vec!["esc"]] {
            let fx = fixture();
            run_in(&fx, RunState::Blocked);
            let (blocker, q) = announce(&fx, "Keep the alias?");

            let keys: Vec<String> = keys.into_iter().map(String::from).collect();
            worker(&fx).keys(&fx.issue.id, &keys).unwrap();

            assert_eq!(unread(&fx), [blocker.id, q.id], "{keys:?}");
            assert!(comment_by_id(&fx, q.id).resolved_at.is_none(), "{keys:?}");
        }
        // a sequence that ends in a choice does answer
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        announce(&fx, "Keep the alias?");
        worker(&fx)
            .keys(&fx.issue.id, &["down".to_string(), "enter".to_string()])
            .unwrap();
        assert!(unread(&fx).is_empty());
    }

    fn show(fx: &Fx, screen: &str) {
        FakeRuntime::new(fake_path(fx))
            .script(json!({ "screen": screen }))
            .unwrap();
    }

    fn keys_sent(fx: &Fx) -> Vec<serde_json::Value> {
        FakeRuntime::new(fake_path(fx))
            .log()
            .into_iter()
            .filter(|e| e.op == "send_keys")
            .map(|e| e.args["keys"].clone())
            .collect()
    }

    #[test]
    fn a_digit_on_a_tab_is_not_the_answer_yet() {
        let fx = fixture();
        let run = run_in(&fx, RunState::Blocked);
        let (blocker, q) = announce(&fx, "Which?");
        show(&fx, TABS_FIRST);

        let after = worker(&fx).keys(&fx.issue.id, &["1".to_string()]).unwrap();

        assert_eq!(keys_sent(&fx), [json!(["1"])]);
        assert_eq!(
            after.state,
            RunState::Blocked,
            "the dialog still waits for Submit"
        );
        assert_eq!(
            fx.ctx.store.get_run(&run.id).unwrap().unwrap().state,
            RunState::Blocked
        );
        assert_eq!(unread(&fx), [blocker.id, q.id]);
        assert!(comment_by_id(&fx, q.id).resolved_at.is_none());
    }

    /// The FYI notes a dialog walk leaves, one per answered tab.
    fn tab_notes(fx: &Fx) -> Vec<String> {
        fx.ctx
            .store
            .comments(&fx.issue.id)
            .unwrap()
            .into_iter()
            .filter(|c| c.kind == CommentType::Fyi)
            .map(|c| c.body)
            .collect()
    }

    #[test]
    fn every_tab_answer_leaves_a_note_with_its_key_and_the_option_it_picked() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        announce(&fx, "Which?");
        show(&fx, TABS_FIRST);
        worker(&fx).keys(&fx.issue.id, &["1".to_string()]).unwrap();
        show(&fx, TABS_SECOND);
        worker(&fx).keys(&fx.issue.id, &["enter".to_string()]).unwrap();
        // a key that only moves the cursor is no answer
        worker(&fx).keys(&fx.issue.id, &["down".to_string()]).unwrap();

        assert_eq!(
            tab_notes(&fx),
            [
                "dialog tab 1 of 2 (First): sent 1 (A)",
                "dialog tab 2 of 2 (Second): sent enter (X)"
            ]
        );
    }

    #[test]
    fn a_typed_reply_on_a_tab_types_into_the_free_text_option_and_is_no_final_answer() {
        let fx = fixture();
        let run = run_in(&fx, RunState::Blocked);
        let (blocker, q) = announce(&fx, "Which?");
        show(&fx, TABS_FIRST);

        let after = worker(&fx).reply(&fx.issue.id, "hi, there!").unwrap();

        // option 3 is `Type something`; every character goes out as a key, Enter ends the answer
        let typed = ["3", "h", "i", ",", "space", "t", "h", "e", "r", "e", "!", "enter"];
        assert_eq!(keys_sent(&fx), [json!(typed)]);
        assert_eq!(
            after.state,
            RunState::Blocked,
            "tab 2 and the review page are still open"
        );
        assert_eq!(
            fx.ctx.store.get_run(&run.id).unwrap().unwrap().state,
            RunState::Blocked
        );
        assert_eq!(unread(&fx), [blocker.id, q.id]);
        assert!(comment_by_id(&fx, q.id).resolved_at.is_none());
        assert_eq!(
            tab_notes(&fx),
            ["dialog tab 1 of 2 (First): typed \"hi, there!\""]
        );
    }

    #[test]
    fn a_typed_reply_does_not_press_the_free_text_digit_when_the_cursor_is_already_there() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        announce(&fx, "Which?");
        // the human pressed 3 in the overlay: the cursor sits on the field, which still reads `Type something.`
        show(
            &fx,
            &TABS_FIRST
                .replace("❯ 1. A", "  1. A")
                .replace("  3. Type", "❯ 3. Type"),
        );

        worker(&fx).reply(&fx.issue.id, "ok").unwrap();

        assert_eq!(
            keys_sent(&fx),
            [json!(["o", "k", "enter"])],
            "a second 3 would be typed into the field"
        );
    }

    #[test]
    fn a_typed_reply_on_the_last_tab_goes_on_to_the_submit_step() {
        let fx = fixture();
        let run = run_in(&fx, RunState::Blocked);
        let (blocker, q) = announce(&fx, "Which?");
        show(&fx, TABS_SECOND);

        // the pane never reaches the review page here (the fake screen is static): no wait, an error
        let err = worker(&fx)
            .reply_with(&fx.issue.id, "why", Duration::ZERO)
            .unwrap_err();

        assert!(err.message.contains("did not show the review page"), "{err:?}");
        assert_eq!(keys_sent(&fx), [json!(["3", "w", "h", "y", "enter"])]);
        assert_eq!(
            fx.ctx.store.get_run(&run.id).unwrap().unwrap().state,
            RunState::Blocked
        );
        assert_eq!(
            unread(&fx),
            [blocker.id, q.id],
            "nothing is settled before the Submit"
        );
    }

    #[test]
    fn a_reply_on_a_question_without_a_free_text_option_is_refused() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        announce(&fx, "Which?");
        show(&fx, "←  ☐ First  ☐ Second  ✔ Submit  →\nPick?\n❯ 1. A\n  2. B");

        let err = worker(&fx).reply(&fx.issue.id, "x").unwrap_err();

        assert!(err.message.contains("free-text"), "{err:?}");
        assert!(keys_sent(&fx).is_empty());
    }

    #[test]
    fn submit_on_the_review_page_presses_enter_only_and_answers_with_what_the_human_chose() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        let (_, q) = announce(&fx, "Which?");
        show(&fx, TABS_REVIEW);

        // the fresh read already shows the review page: the digit would land on `2. Cancel`, so it is dropped
        let after = worker(&fx)
            .keys(&fx.issue.id, &["2".to_string(), SUBMIT_KEY.to_string()])
            .unwrap();

        assert_eq!(keys_sent(&fx), [json!(["enter"])]);
        assert_eq!(after.state, RunState::Working);
        assert!(unread(&fx).is_empty());
        let answer = fx.ctx.store.comments(&fx.issue.id).unwrap().pop().unwrap();
        assert_eq!(
            (answer.kind, answer.reply_to, answer.body.as_str()),
            (
                CommentType::Answer,
                Some(q.id),
                "answered in the worker pane: First: Pick A or B? → A; Second: Pick X or Y? → Y (last keys: enter)"
            )
        );
    }

    #[test]
    fn submit_after_the_last_tab_sends_its_digit_and_settles_nothing_when_the_review_page_never_shows() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        let (blocker, q) = announce(&fx, "Which?");
        show(&fx, TABS_SECOND);

        let err = worker(&fx)
            .keys_with(
                &fx.issue.id,
                &["2".to_string(), SUBMIT_KEY.to_string()],
                Duration::ZERO,
            )
            .unwrap_err();

        assert!(err.message.contains("did not show the review page"), "{err:?}");
        assert_eq!(keys_sent(&fx), [json!(["2"])]);
        assert_eq!(unread(&fx), [blocker.id, q.id]);
        assert!(comment_by_id(&fx, q.id).resolved_at.is_none());
        let run = worker(&fx).show(&fx.issue.id).unwrap().run;
        assert_eq!(run.state, RunState::Blocked);
    }

    #[test]
    fn submit_is_refused_before_any_key_when_the_pane_is_not_on_the_last_tab_or_the_review_page() {
        for screen in [TABS_FIRST, "Pick?\n❯ 1. A\n  2. B", ""] {
            let fx = fixture();
            run_in(&fx, RunState::Blocked);
            announce(&fx, "Which?");
            show(&fx, screen);

            let err = worker(&fx)
                .keys_with(
                    &fx.issue.id,
                    &["2".to_string(), SUBMIT_KEY.to_string()],
                    Duration::ZERO,
                )
                .unwrap_err();

            assert!(err.message.contains("last question"), "{screen:?}: {err:?}");
            assert!(keys_sent(&fx).is_empty(), "{screen:?}");
        }
    }

    #[test]
    fn submit_on_a_review_page_with_the_cursor_on_cancel_sends_no_key_at_all() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        announce(&fx, "Which?");
        show(
            &fx,
            &TABS_REVIEW
                .replace("❯ 1. Submit", "  1. Submit")
                .replace("  2. Cancel", "❯ 2. Cancel"),
        );

        let err = worker(&fx)
            .keys_with(
                &fx.issue.id,
                &["1".to_string(), SUBMIT_KEY.to_string()],
                Duration::ZERO,
            )
            .unwrap_err();

        assert!(err.message.contains("cursor is not on"), "{err:?}");
        assert!(keys_sent(&fx).is_empty());
    }

    #[test]
    fn without_a_review_block_the_answer_states_only_the_keys_it_really_sent() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        announce(&fx, "Which?");
        // the heading is reworded: no trail can be read, and "sent 2 enter" must not pose as every tab's key
        show(&fx, &TABS_REVIEW.replace("Review your answers", "Your answers"));

        worker(&fx)
            .keys(&fx.issue.id, &["2".to_string(), SUBMIT_KEY.to_string()])
            .unwrap();

        let answer = fx.ctx.store.comments(&fx.issue.id).unwrap().pop().unwrap();
        assert_eq!(
            answer.body,
            "answered in the worker pane: last keys: enter (the answer of each tab is in its FYI note)"
        );
    }

    #[test]
    fn enter_on_the_review_page_settles_the_question_with_the_review_too() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        announce(&fx, "Which?");
        show(&fx, TABS_REVIEW);

        worker(&fx).keys(&fx.issue.id, &["enter".to_string()]).unwrap();

        assert_eq!(keys_sent(&fx), [json!(["enter"])]);
        let answer = fx.ctx.store.comments(&fx.issue.id).unwrap().pop().unwrap();
        assert!(
            answer
                .body
                .ends_with("First: Pick A or B? → A; Second: Pick X or Y? → Y (last keys: enter)"),
            "{}",
            answer.body
        );
    }

    /// A runtime whose screen changes in the middle of a call: the fake's scripted screen is static, so
    /// this one swaps in `then` when the `at`-th `read` starts (the review page rendering a moment after
    /// the last key). One thread, one counter: no timing, no race on the fake's file.
    struct Flip {
        inner: FakeRuntime,
        path: PathBuf,
        then: String,
        at: u32,
        reads: Arc<std::sync::atomic::AtomicU32>,
    }

    impl AgentRuntime for Flip {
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
            self.inner.prompt(h, text, until, timeout_ms)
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
            let n = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            if n == self.at {
                FakeRuntime::new(self.path.clone())
                    .script(json!({ "screen": self.then }))
                    .unwrap();
            }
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

    /// A worker whose pane shows the review page from its `at`-th read on; the counter says how many
    /// reads happened.
    fn worker_showing_the_review_from_read(
        fx: &Fx,
        at: u32,
    ) -> (Worker<'_>, Arc<std::sync::atomic::AtomicU32>) {
        let reads = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let rt = Flip {
            inner: FakeRuntime::new(fake_path(fx)),
            path: fake_path(fx),
            then: TABS_REVIEW.to_string(),
            at,
            reads: Arc::clone(&reads),
        };
        let w = Worker {
            ctx: &fx.ctx,
            rt: Box::new(rt),
            vcs: GitCli,
        };
        (w, reads)
    }

    fn fyi_bodies(fx: &Fx) -> Vec<String> {
        fx.ctx
            .store
            .comments(&fx.issue.id)
            .unwrap()
            .into_iter()
            .filter(|c| c.kind == CommentType::Fyi)
            .map(|c| c.body)
            .collect()
    }

    #[test]
    fn a_whole_two_tab_walk_reaches_the_pane_as_1_2_enter_and_settles_with_the_review() {
        let fx = fixture();
        let run = run_in(&fx, RunState::Blocked);
        let (_, q) = announce(&fx, "Which?");

        // tab 1: a digit, the run stays blocked
        show(&fx, TABS_FIRST);
        let mid = worker(&fx).keys(&fx.issue.id, &["1".to_string()]).unwrap();
        assert_eq!(mid.state, RunState::Blocked);

        // tab 2 + submit, exactly the keys the overlay sends; the review page renders on the 3rd read:
        // read 1 = before the keys, read 2 = the first look for the page (still the last tab), read 3 = page
        show(&fx, TABS_SECOND);
        let (w, reads) = worker_showing_the_review_from_read(&fx, 3);
        let after = w
            .keys_with(
                &fx.issue.id,
                &["2".to_string(), SUBMIT_KEY.to_string()],
                Duration::from_secs(2),
            )
            .unwrap();

        assert_eq!(keys_sent(&fx), [json!(["1"]), json!(["2"]), json!(["enter"])]);
        assert!(
            reads.load(std::sync::atomic::Ordering::SeqCst) >= 3,
            "it waited for the page"
        );
        assert_eq!(after.state, RunState::Working);
        assert_eq!(
            fx.ctx.store.get_run(&run.id).unwrap().unwrap().state,
            RunState::Working
        );
        assert!(unread(&fx).is_empty());
        assert_eq!(
            fyi_bodies(&fx),
            [
                "dialog tab 1 of 2 (First): sent 1 (A)",
                "dialog tab 2 of 2 (Second): sent 2 (Y)"
            ]
        );
        let answer = fx.ctx.store.comments(&fx.issue.id).unwrap().pop().unwrap();
        assert_eq!(
            (answer.kind, answer.reply_to, answer.body.as_str()),
            (
                CommentType::Answer,
                Some(q.id),
                "answered in the worker pane: First: Pick A or B? → A; Second: Pick X or Y? → Y (last keys: 2 enter)"
            )
        );
        assert!(
            comment_by_id(&fx, q.id).resolved_at.is_some(),
            "the question is settled"
        );
    }

    #[test]
    fn a_typed_reply_on_the_last_tab_types_submits_and_settles_when_the_review_page_shows() {
        let fx = fixture();
        let run = run_in(&fx, RunState::Blocked);
        let (_, q) = announce(&fx, "Which?");
        show(&fx, TABS_SECOND);
        // read 1 = the tab check, read 2 = still the last tab, read 3 = the review page
        let (w, reads) = worker_showing_the_review_from_read(&fx, 3);

        let after = w.reply_with(&fx.issue.id, "why", Duration::from_secs(2)).unwrap();

        assert_eq!(
            keys_sent(&fx),
            [json!(["3", "w", "h", "y", "enter"]), json!(["enter"])]
        );
        assert!(
            reads.load(std::sync::atomic::Ordering::SeqCst) >= 3,
            "it waited for the page"
        );
        assert_eq!(after.state, RunState::Working);
        assert_eq!(
            fx.ctx.store.get_run(&run.id).unwrap().unwrap().state,
            RunState::Working
        );
        assert!(unread(&fx).is_empty());
        assert_eq!(fyi_bodies(&fx), ["dialog tab 2 of 2 (Second): typed \"why\""]);
        let answer = fx.ctx.store.comments(&fx.issue.id).unwrap().pop().unwrap();
        assert_eq!(
            (answer.kind, answer.reply_to, answer.body.as_str()),
            (
                CommentType::Answer,
                Some(q.id),
                "answered in the worker pane: First: Pick A or B? → A; Second: Pick X or Y? → Y (last keys: a typed reply, enter)"
            )
        );
    }

    #[test]
    fn a_cursor_move_on_a_tab_keeps_the_run_blocked_and_the_walk_can_still_be_answered() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        let (blocker, q) = announce(&fx, "Which?");
        show(&fx, TABS_FIRST);

        let after = worker(&fx).keys(&fx.issue.id, &["down".to_string()]).unwrap();

        assert_eq!(keys_sent(&fx), [json!(["down"])]);
        assert_eq!(after.state, RunState::Blocked, "the dialog is still open");
        assert_eq!(unread(&fx), [blocker.id, q.id]);
        assert!(comment_by_id(&fx, q.id).resolved_at.is_none());

        // the next call sees a blocked run, so the review page still settles the question
        show(&fx, TABS_REVIEW);
        let done = worker(&fx).keys(&fx.issue.id, &["enter".to_string()]).unwrap();

        assert_eq!(done.state, RunState::Working);
        assert!(unread(&fx).is_empty());
        let answer = fx.ctx.store.comments(&fx.issue.id).unwrap().pop().unwrap();
        assert_eq!((answer.kind, answer.reply_to), (CommentType::Answer, Some(q.id)));
        assert!(
            answer.body.contains("Second: Pick X or Y? → Y"),
            "{}",
            answer.body
        );
    }

    #[test]
    fn keys_that_only_move_the_cursor_leave_a_blocked_run_alone_but_esc_still_unblocks() {
        for key in ["up", "down", "left", "right", "tab"] {
            let fx = fixture();
            run_in(&fx, RunState::Blocked);
            announce(&fx, "Which?");
            show(&fx, TABS_FIRST);

            let after = worker(&fx).keys(&fx.issue.id, &[key.to_string()]).unwrap();

            assert_eq!(after.state, RunState::Blocked, "{key}");
        }

        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        announce(&fx, "Which?");
        show(&fx, TABS_FIRST);
        let after = worker(&fx).keys(&fx.issue.id, &["esc".to_string()]).unwrap();
        assert_eq!(after.state, RunState::Working, "esc dismisses the dialog");
    }

    #[test]
    fn cancel_on_the_review_page_is_recorded_as_a_cancel_not_as_the_answers() {
        let cancel_cursor = TABS_REVIEW
            .replace("❯ 1. Submit", "  1. Submit")
            .replace("  2. Cancel", "❯ 2. Cancel");
        for (screen, keys, sent) in [
            (TABS_REVIEW.to_string(), vec!["2"], "2"),
            (cancel_cursor, vec!["enter"], "enter"),
        ] {
            let fx = fixture();
            run_in(&fx, RunState::Blocked);
            announce(&fx, "Which?");
            show(&fx, &screen);

            let after = worker(&fx)
                .keys(
                    &fx.issue.id,
                    &keys.iter().map(|k| k.to_string()).collect::<Vec<_>>(),
                )
                .unwrap();

            assert_eq!(after.state, RunState::Working, "the dialog is gone: {keys:?}");
            let answer = fx.ctx.store.comments(&fx.issue.id).unwrap().pop().unwrap();
            assert_eq!(
                answer.body,
                format!("cancelled the dialog in the worker pane: sent {sent}"),
                "{keys:?}"
            );
        }
    }

    #[test]
    fn submit_never_presses_enter_without_the_review_page_or_with_the_cursor_on_cancel() {
        let fx = fixture();
        let run = run_in(&fx, RunState::Blocked);
        let h = Worker::handle(&run).unwrap();
        let w = worker(&fx);

        show(&fx, TABS_SECOND);
        let err = w.submit_review(&h, Duration::ZERO).unwrap_err();
        assert!(err.message.contains("did not show the review page"), "{err:?}");

        show(
            &fx,
            &TABS_REVIEW
                .replace("❯ 1. Submit", "  1. Submit")
                .replace("  2. Cancel", "❯ 2. Cancel"),
        );
        let err = w.submit_review(&h, Duration::ZERO).unwrap_err();
        assert!(err.message.contains("cursor is not on"), "{err:?}");

        assert!(keys_sent(&fx).is_empty(), "no Enter went out");
    }

    #[test]
    fn a_nudge_is_a_reminder_not_an_answer() {
        let fx = fixture();
        run_in(&fx, RunState::Stalled);
        let (blocker, q) = announce(&fx, "Keep the alias?");

        worker(&fx).nudge(&fx.issue.id).unwrap();

        assert_eq!(unread(&fx), [blocker.id, q.id]);
        assert!(comment_by_id(&fx, q.id).resolved_at.is_none());
    }

    #[test]
    fn a_run_that_was_not_waiting_on_the_human_settles_nothing() {
        let fx = fixture();
        run_in(&fx, RunState::Working);
        let (blocker, q) = announce(&fx, "Keep the alias?");

        worker(&fx).reply(&fx.issue.id, "carry on").unwrap();

        assert_eq!(unread(&fx), [blocker.id, q.id]);
        assert!(comment_by_id(&fx, q.id).resolved_at.is_none());
    }

    #[test]
    fn only_the_newest_open_question_is_answered_by_one_answer() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        let older = say(&fx, "agent:asf-1", CommentType::Question, "First?");
        let newer = say(&fx, "agent:asf-1", CommentType::Question, "Second?");

        worker(&fx).keys(&fx.issue.id, &["1".to_string()]).unwrap();

        assert!(comment_by_id(&fx, newer.id).resolved_at.is_some());
        assert!(
            comment_by_id(&fx, older.id).resolved_at.is_none(),
            "the dialog on the screen is the newest question"
        );
    }

    #[test]
    fn a_scope_request_is_left_to_scope_add() {
        let fx = fixture();
        run_in(&fx, RunState::Blocked);
        let (blocker, q) = announce(&fx, "SCOPE: Cargo.toml because a new dependency is needed");

        // refusing the grant: the QUESTION stays open (the CLI tests pin this), the screen is read
        worker(&fx).keys(&fx.issue.id, &["2".to_string()]).unwrap();

        assert!(comment_by_id(&fx, q.id).resolved_at.is_none());
        assert!(!unread(&fx).contains(&blocker.id));
    }

    #[test]
    fn a_worker_that_ended_its_turn_with_an_open_blocker_waits_for_the_owner() {
        let fx = fixture();
        parked(&fx, "idle");
        let asked = blocker_by_worker(&fx);
        let seen = tick_watch(&fx);
        let run = now_run(&fx);
        assert_eq!(run.state, RunState::Blocked);
        assert_eq!(run.exit_reason.as_deref(), Some("ffmpeg is missing"));
        assert!(
            seen.transitions[0].detail.starts_with("waits for you"),
            "{}",
            seen.transitions[0].detail
        );
        assert_eq!(owner_wait_of(&fx.ctx.store, &run).unwrap(), Some(asked.id));
        // no second transition, and nothing turns it into a stalled run
        FakeRuntime::new(fake_path(&fx))
            .script(json!({ "info": [{ "state": "idle" }] }))
            .unwrap();
        assert!(tick_watch(&fx).transitions.is_empty());
        assert_eq!(now_run(&fx).state, RunState::Blocked);
    }

    #[test]
    fn a_worker_still_inside_its_turn_is_not_waiting() {
        let fx = fixture();
        parked(&fx, "working");
        blocker_by_worker(&fx);
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Working);
    }

    #[test]
    fn a_reply_resumes_the_worker_and_answers_the_blocker() {
        let fx = fixture();
        parked(&fx, "idle");
        let asked = blocker_by_worker(&fx);
        tick_watch(&fx);
        let run = worker(&fx).reply(&fx.issue.id, "installed it").unwrap();
        assert_eq!(run.state, RunState::Working);
        assert_eq!(run.exit_reason.as_deref(), Some("resumed by a reply"));
        assert_eq!(answers_to(&fx, asked.id), 1);
        assert_eq!(owner_wait_of(&fx.ctx.store, &run).unwrap(), None);
    }

    #[test]
    fn activity_in_the_pane_ends_the_wait_without_answering_in_the_owners_name() {
        let fx = fixture();
        parked(&fx, "idle");
        let asked = say(&fx, "agent:asf-1", CommentType::Question, "install ffmpeg?");
        tick_watch(&fx);
        agent(&fx, "working");
        tick_watch(&fx);
        assert_eq!(now_run(&fx).state, RunState::Working);
        assert_eq!(answers_to(&fx, asked.id), 0);
        // nobody answered: it waits again when the turn ends
        agent(&fx, "idle");
        tick_watch(&fx);
        assert_eq!(
            owner_wait_of(&fx.ctx.store, &now_run(&fx)).unwrap(),
            Some(asked.id)
        );
    }

    fn agent(fx: &Fx, state: &str) {
        FakeRuntime::new(fake_path(fx))
            .script(json!({ "info": [{ "state": state }] }))
            .unwrap();
    }

    fn human_says(fx: &Fx, kind: CommentType, body: &str, reply_to: Option<i64>) {
        fx.ctx
            .store
            .add_comment(&NewComment {
                issue_id: fx.issue.id.clone(),
                author: LANE_HUMAN.into(),
                kind,
                to_lane: "asf-1".into(),
                body: body.into(),
                reply_to,
            })
            .unwrap();
    }

    #[test]
    fn an_answer_posted_as_a_comment_is_typed_into_the_idle_pane() {
        for (asked_as, said_as) in [
            (CommentType::Question, CommentType::Answer),
            (CommentType::Blocker, CommentType::Answer),
            (CommentType::Blocker, CommentType::Fyi),
        ] {
            let fx = fixture();
            parked(&fx, "idle");
            let asked = say(&fx, "agent:asf-1", asked_as, "install ffmpeg?");
            tick_watch(&fx);
            let reply_to = (said_as == CommentType::Answer).then_some(asked.id);
            human_says(&fx, said_as, "installed it", reply_to);
            agent(&fx, "idle");
            tick_watch(&fx);
            let sent = prompts(&fx);
            assert!(
                sent.iter().any(|p| p.contains("installed it")),
                "{asked_as:?}/{said_as:?}: {sent:?}"
            );
            assert_eq!(now_run(&fx).state, RunState::Working);
        }
    }

    #[test]
    fn a_grant_label_marked_as_recommended_is_still_a_grant() {
        let q = "SCOPE: docs/a.md because x";
        for label in ["Grant docs/a.md (Recommended)", "Grant docs/a.md (Zalecane)"] {
            assert_eq!(
                dialog_grant(q, label),
                Some(vec!["docs/a.md".to_string()]),
                "{label}"
            );
        }
        assert_eq!(dialog_grant(q, "Grant docs/b.md (Recommended)"), None);
    }

    #[test]
    fn the_question_of_an_open_dialog_is_known_until_it_is_answered() {
        let fx = fixture();
        let run = run_in(&fx, RunState::Working);
        let asked = say(&fx, "agent:asf-1", CommentType::Question, "Pick one?");
        assert_eq!(
            open_dialog_questions(&fx.ctx.store, &run).unwrap(),
            Vec::<i64>::new()
        );
        fx.ctx
            .store
            .append_event(&NewEvent {
                kind: DIALOG_ASKED.into(),
                issue_id: Some(fx.issue.id.clone()),
                run_id: Some(run.id.clone()),
                actor: None,
                payload: json!({ "tool_use_id": "t", "questions": [{ "id": asked.id, "text": "Pick one?" }] }),
            })
            .unwrap();
        assert_eq!(open_dialog_questions(&fx.ctx.store, &run).unwrap(), [asked.id]);
        human_says(&fx, CommentType::Answer, "the first", Some(asked.id));
        assert_eq!(
            open_dialog_questions(&fx.ctx.store, &run).unwrap(),
            Vec::<i64>::new()
        );
    }

    #[test]
    fn an_answer_given_before_the_first_look_is_typed_into_the_pane_once() {
        for asked_as in [CommentType::Question, CommentType::Blocker] {
            let fx = fixture();
            parked(&fx, "idle");
            let asked = say(&fx, "agent:asf-1", asked_as, "install ffmpeg?");
            human_says(&fx, CommentType::Answer, "installed it", Some(asked.id));
            tick_watch(&fx);
            agent(&fx, "idle");
            tick_watch(&fx);
            let sent = prompts(&fx);
            let n = sent.iter().filter(|p| p.contains("installed it")).count();
            assert_eq!(n, 1, "{asked_as:?}: {sent:?}");
            assert_eq!(now_run(&fx).state, RunState::Working);
        }
    }

    #[test]
    fn an_answer_the_worker_has_read_is_not_typed_again() {
        let fx = fixture();
        parked(&fx, "idle");
        let asked = say(&fx, "agent:asf-1", CommentType::Question, "install ffmpeg?");
        human_says(&fx, CommentType::Answer, "installed it", Some(asked.id));
        fx.ctx.store.mark_read("asf-1", &fx.issue.id).unwrap();
        tick_watch(&fx);
        assert!(prompts(&fx).is_empty(), "{:?}", prompts(&fx));
    }

    #[test]
    fn a_key_on_an_idle_pane_that_was_not_marked_yet_answers_nothing() {
        let fx = fixture();
        parked(&fx, "idle");
        let asked = blocker_by_worker(&fx);
        worker(&fx).keys(&fx.issue.id, &["enter".to_string()]).unwrap();
        assert_eq!(answers_to(&fx, asked.id), 0);
    }

    #[test]
    fn open_and_closed_are_judged_for_each_question_of_every_dialog() {
        let fx = fixture();
        let run = run_in(&fx, RunState::Blocked);
        let first = say(&fx, "agent:asf-1", CommentType::Question, "Which drink?");
        let second = say(&fx, "agent:asf-1", CommentType::Question, "Which size?");
        asked_dialog(&fx, "a", &first);
        asked_dialog(&fx, "b", &second);
        assert_eq!(
            open_dialog_questions(&fx.ctx.store, &run).unwrap(),
            [first.id, second.id]
        );
        fx.ctx
            .store
            .append_event(&NewEvent {
                kind: DIALOG_CLOSED.into(),
                issue_id: Some(fx.issue.id.clone()),
                run_id: Some(run.id.clone()),
                actor: None,
                payload: json!({ "ids": [first.id] }),
            })
            .unwrap();
        assert_eq!(open_dialog_questions(&fx.ctx.store, &run).unwrap(), [second.id]);
    }

    #[test]
    fn a_key_on_a_new_tab_row_answers_no_question_by_itself() {
        let fx = fixture();
        let q = asking(&fx, "idle", NEW_TABS);
        tick_watch(&fx);
        let run = worker(&fx).keys(&fx.issue.id, &["1".to_string()]).unwrap();
        assert_eq!(run.state, RunState::Blocked);
        assert_eq!(answers_to(&fx, q.id), 0);
    }

    #[test]
    fn a_key_answers_a_one_question_dialog_of_the_new_layout() {
        let fx = fixture();
        asking(&fx, "idle", NEW_ONE);
        tick_watch(&fx);
        let run = worker(&fx).keys(&fx.issue.id, &["2".to_string()]).unwrap();
        assert_eq!(run.state, RunState::Working);
    }

    #[test]
    fn a_key_on_a_tab_row_in_a_short_pane_answers_no_question_by_itself() {
        let fx = fixture();
        let q = asking(&fx, "idle", NEW_TABS);
        shows_in_a_short_pane(&fx, "working", NEW_TABS);
        tick_watch(&fx);
        shows_in_a_short_pane(&fx, "working", NEW_TABS);
        let run = worker(&fx).keys(&fx.issue.id, &["1".to_string()]).unwrap();
        assert_eq!(run.state, RunState::Blocked);
        assert_eq!(answers_to(&fx, q.id), 0);
    }

    #[test]
    fn an_answer_that_could_not_be_sent_is_not_tried_again_after_a_later_failure() {
        let fx = fixture();
        let run = parked(&fx, "idle");
        let asked = say(&fx, "agent:asf-1", CommentType::Question, "install ffmpeg?");
        human_says(&fx, CommentType::Answer, "installed it", Some(asked.id));
        let reply = fx.ctx.store.comments(&fx.issue.id).unwrap().pop().unwrap();
        for comment in [reply.id, reply.id + 100] {
            fx.ctx
                .store
                .append_event(&NewEvent {
                    kind: ANSWER_UNSENT.into(),
                    issue_id: Some(fx.issue.id.clone()),
                    run_id: Some(run.id.clone()),
                    actor: None,
                    payload: json!({ "comment_id": comment }),
                })
                .unwrap();
        }
        assert!(!worker(&fx).send_answer(&run, &reply).unwrap());
        assert!(prompts(&fx).is_empty(), "{:?}", prompts(&fx));
    }
}
