//! `klobuk hook pre-tool|post-tool|stop|permission|status` — Claude Code hooks run inside a worker session.
//!
//! Contract (verified live, see memory `asf-herdr-cli-facts`): JSON on stdin, decisions as JSON on
//! stdout with exit 0. A hook that cannot find its run context, or hits an internal error, prints
//! nothing on stdout and exits 0: the factory must never wedge a session by accident.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use globset::{Glob, GlobSetBuilder};
use klobuk_core::config::Questions;
use klobuk_core::redact::redact_home_paths;
use klobuk_core::run::{owner_ask, ANSWER_SENT, DIALOG_ASKED, DIALOG_CLOSED};
use klobuk_core::*;
use serde_json::{json, Value};

use crate::cli::{Cli, HookCmd};
use crate::ctx::{limits_path, record_status, Ctx, ENV_ISSUE};
use crate::output::{AppError, Rendered};
use crate::tui::snapshot::unanswered_questions;
use crate::worker::{
    answer_of, delivered_answers, dialog_call, dialog_grant, dialog_ids, dialog_ids_asking, dialog_record,
    grant_scope, held_ids_asking, held_questions, hold_mark, hold_release, klobuk_cmd, mark_waiting,
    note_alive, open_dialog_questions, DialogRecord, COST_OFFSET, DIALOG_RETURNED, HELD, REOPENING, RUN_STOP,
    WAITS_FOR_OWN_WORK,
};

pub const ENV_RUN: &str = "KLOBUK_RUN";

/// How many running tasks the stop message names, and how long each name may be.
const TASKS_NAMED: usize = 3;
const TASK_CHARS: usize = 80;

pub fn run(cli: &Cli, cmd: &HookCmd) -> Result<Rendered, AppError> {
    match inner(cli, cmd) {
        Ok(text) => Rendered::new(&Value::Null, text),
        Err(e) => {
            eprintln!("klobuk hook: {} (ignored)", e.message);
            Rendered::new(&Value::Null, "")
        }
    }
}

fn read_stdin() -> Result<Value, AppError> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let raw = raw.trim_start_matches('\u{feff}');
    if raw.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(raw).map_err(|e| AppError::validation(format!("hook stdin is not JSON: {e}")))
}

/// The run this hook acts for: `KLOBUK_RUN`, else the latest active run of `KLOBUK_ISSUE`.
fn locate_run(ctx: &Ctx) -> Result<Option<Run>, AppError> {
    if let Ok(id) = std::env::var(ENV_RUN) {
        if !id.trim().is_empty() {
            return Ok(ctx.store.get_run(id.trim())?);
        }
    }
    if let Ok(issue) = std::env::var(ENV_ISSUE) {
        if let Ok(id) = issue.trim().parse::<IssueId>() {
            return Ok(ctx.store.runs(Some(&id), true)?.into_iter().last());
        }
    }
    Ok(None)
}

/// Keeps the account's usage limits the status line input carries (`rate_limits`, absent before the
/// first response of a session) where every repository's factory reads them. A failure only costs the
/// reading, never the status line.
fn record_usage(input: &Value) {
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let Some(path) = limits_path() else {
        return;
    };
    if let Err(e) = record_status(&path, input, now) {
        eprintln!("klobuk hook: cannot record the usage limits: {e}");
    }
}

fn inner(cli: &Cli, cmd: &HookCmd) -> Result<String, AppError> {
    let input = read_stdin()?;
    // before the context: the limits are the account's, whatever this session can resolve here
    if matches!(cmd, HookCmd::Status) {
        record_usage(&input);
    }
    let ctx = Ctx::load(cli)?;
    let Some(run) = locate_run(&ctx)? else {
        eprintln!("klobuk hook: no run context (KLOBUK_RUN / KLOBUK_ISSUE); nothing to do");
        return Ok(String::new());
    };
    note_alive(&ctx.root, &run);
    let dialog = input.get("tool_name").and_then(Value::as_str) == Some("AskUserQuestion");
    match cmd {
        HookCmd::PreTool if dialog => match ctx.config.worker.questions {
            Questions::Dialog => record_dialog(&ctx, &run, &input, false).map(|_| String::new()),
            Questions::Klobuk => ask_in_klobuk(&ctx, &run, &input),
        },
        HookCmd::PreTool => pre_tool(&ctx, &run, &input),
        HookCmd::PostTool => {
            if dialog {
                record_answers(&ctx, &run, &input)?;
            }
            post_tool(&ctx, &run, &input)
        }
        // the `Interrupt` hook runs the same command
        HookCmd::Stop if input["hook_event_name"] == "Interrupt" => {
            record_interrupt(&ctx, &run).map(|()| String::new())
        }
        HookCmd::Stop => stop(&ctx, &run, &input),
        HookCmd::Status => status(&ctx, &run, &input),
        HookCmd::Permission => permission(&ctx, &run, &input),
    }
}

fn deny(reason: &str) -> String {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason
        }
    })
    .to_string()
}

fn block(reason: &str) -> String {
    json!({ "decision": "block", "reason": reason }).to_string()
}

fn canonical(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    // the file may not exist yet: canonicalize the nearest existing ancestor
    let mut parts = Vec::new();
    let mut cur = p.to_path_buf();
    while !cur.exists() {
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) => {
                parts.push(name.to_os_string());
                cur = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
    let mut out = std::fs::canonicalize(&cur).unwrap_or(cur);
    for part in parts.iter().rev() {
        out.push(part);
    }
    out
}

/// Path of `file` relative to the worktree, forward slashes; `None` when outside.
fn relative_to_worktree(root: &Path, worktree_rel: &str, file: &Path) -> Option<String> {
    let wt = canonical(&root.join(worktree_rel));
    let f = canonical(file);
    let rel = f.strip_prefix(&wt).ok()?;
    // A non-existent tail is appended lexically by `canonical`, so `..`/`.` could survive; refuse
    // them outright instead of trusting a string prefix check (reviewer finding).
    if rel
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(rel.to_string_lossy().replace('\\', "/"))
}

/// `text` with every path under a home directory starting with `~`: a worker may copy a hook message
/// into a comment, which would put the account name into the public export.
fn without_home(text: &str) -> String {
    let homes: Vec<String> = ["USERPROFILE", "HOME"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|h| h.to_string_lossy().into_owned())
        .collect();
    let homes: Vec<&str> = homes.iter().map(String::as_str).collect();
    redact_home_paths(text, &homes).into_owned()
}

/// Why the run may not edit any more, `None` when it may. The budget is decided by comparing the cost
/// with the budget row, never by the stored state: an operator can raise the budget (`klobuk run budget`,
/// or SQL) without the state following, and that must be enough (asf-66, 2026-11-09). The tool-call cap
/// has no row to compare with, so a run it tripped (`over_budget` past the cap) stays stopped.
fn edits_stopped(ctx: &Ctx, run: &Run) -> Option<String> {
    let cap = ctx.config.worker.max_tool_calls as i64;
    if run.state == RunState::Aborted {
        Some("is aborted".into())
    } else if let Some(b) = run.budget_usd.filter(|b| run.cost_usd > *b) {
        Some(format!("is over its budget (${:.2} of ${b:.2})", run.cost_usd))
    } else if run.state == RunState::OverBudget && cap > 0 && run.tool_calls > cap {
        Some(format!("exceeded max_tool_calls ({cap})"))
    } else {
        None
    }
}

fn pre_tool(ctx: &Ctx, run: &Run, input: &Value) -> Result<String, AppError> {
    let tool = input.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if !matches!(tool, "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
        return Ok(String::new());
    }
    let Some(file) = input.pointer("/tool_input/file_path").and_then(Value::as_str) else {
        return Ok(String::new());
    };
    if let Some(why) = edits_stopped(ctx, run) {
        let reason = if run.state == RunState::Aborted {
            format!(
                "klobuk: run {} is aborted. Stop anything you started that is still running and end your turn. Change and commit nothing.",
                run.id
            )
        } else {
            format!(
                "klobuk: run {} {why}, so every file edit is refused from now on, the report included. Do not change files any other way and do not run `issue finish`. Stop anything you started that is still running, commit what is already changed (explicit paths), post `{klobuk} issue comment {id} --type STATUS --to human --body \"...\"` saying what is done and what is left, then end your turn. The owner decides what happens next.",
                run.id,
                klobuk = klobuk_cmd(),
                id = run.issue_id,
            )
        };
        return Ok(deny(&reason));
    }
    let issue = ctx
        .store
        .get_issue(&run.issue_id)?
        .ok_or_else(|| AppError::not_found("issue of run"))?;
    let Some(rel) = relative_to_worktree(&ctx.root, &run.worktree, Path::new(file)) else {
        // a path relative to the repo root that is not in a worktree belongs to the main checkout
        let worktrees: PathBuf = Path::new(&ctx.config.repo.worktrees_dir)
            .components()
            .filter(|c| !matches!(c, std::path::Component::CurDir))
            .collect();
        let main_rel = relative_to_worktree(&ctx.root, "", Path::new(file))
            .filter(|rel| !Path::new(rel).starts_with(&worktrees));
        let shown = without_home(file);
        let reason = match main_rel {
            Some(rel) => format!(
                "klobuk: `{shown}` is outside your worktree `{}`, the only place you may edit. You addressed the main checkout: make the change in your own copy, `{rel}` under your worktree.",
                run.worktree
            ),
            None => format!(
                "klobuk: `{shown}` is outside your worktree `{}`, the only place you may write. Write temporary files, logs and throwaway scripts to `.factory/runs/{id}/scratch/` inside your worktree instead, even if your system prompt names another temp or scratchpad directory.",
                run.worktree,
                id = run.issue_id,
            ),
        };
        ctx.store.append_event(&NewEvent {
            kind: "hook.denied".into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some("hook".into()),
            payload: json!({ "tool": tool, "file": file, "reason": "outside_worktree" }),
        })?;
        return Ok(deny(&reason));
    };
    // The finish ritual writes the report under .factory/runs/<issue>/ inside the worktree; that
    // directory is gitignored and never part of the verified diff, so it is exempt from the scope.
    let report_dir = format!(".factory/runs/{}/", run.issue_id);
    if rel.starts_with(&report_dir) {
        return Ok(String::new());
    }
    if issue.file_scope.is_empty() {
        return Ok(String::new());
    }
    let mut b = GlobSetBuilder::new();
    for g in &issue.file_scope {
        b.add(Glob::new(g).map_err(|e| AppError::validation(format!("bad scope glob `{g}`: {e}")))?);
    }
    let set = b.build().map_err(|e| AppError::validation(e.to_string()))?;
    if set.is_match(&rel) {
        return Ok(String::new());
    }
    let reason = format!(
        "klobuk: `{rel}` is outside the file scope of {id} ({scope}), so this edit is refused. If the task needs this file, ask the owner for it instead of putting the change somewhere else. First finish and commit everything that does not depend on it. Then ask in your question dialog (AskUserQuestion in Claude Code): the question text is `SCOPE: <path> because <reason>`, option 1 is exactly `Grant <path>`, option 2 refuses. Ask for all the files you need right now at once, as one comma-separated `<path>` list in both places. Once granted, the files are in your scope when the dialog returns. More under \"Asking the owner\" in your brief.",
        id = issue.id,
        scope = issue.file_scope.join(", "),
    );
    ctx.store.append_event(&NewEvent {
        kind: "hook.denied".into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some("hook".into()),
        payload: json!({ "tool": tool, "file": rel, "reason": "outside_scope" }),
    })?;
    Ok(deny(&reason))
}

/// The text of a recorded QUESTION: the exact question and every option.
fn question_body(q: &Value) -> Option<String> {
    let text = q.get("question")?.as_str()?;
    let mut body = format!("{text}\n\nOptions:");
    for o in q.get("options")?.as_array()? {
        let label = o.get("label").and_then(Value::as_str).unwrap_or("");
        let description = o.get("description").and_then(Value::as_str).unwrap_or("");
        body.push_str(&format!("\n- {label}: {description}"));
    }
    Some(body)
}

/// One QUESTION to the human per question of the dialog that is about to open. An open record of the
/// same question is closed: one the worker posted by hand, or one of an earlier dialog that ended
/// without an answer. The new record carries the question on. With `held` (klobuk asks, no dialog) a
/// record of the very same question whose answer no session has got is taken over instead, so a
/// question asked again after a lost session is not open twice and finds its answer. Returns the
/// id and the text of each.
fn record_dialog(ctx: &Ctx, run: &Run, input: &Value, held: bool) -> Result<Vec<(i64, String)>, AppError> {
    let Some(questions) = input.pointer("/tool_input/questions").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let author = format!("agent:{}", run.issue_id);
    let mut recorded = Vec::new();
    let mut asked_ids = Vec::new();
    for q in questions {
        let (Some(text), Some(body)) = (q["question"].as_str(), question_body(q)) else {
            continue;
        };
        if held {
            if let Some(id) =
                taken_over(ctx, &run.issue_id, q)?.filter(|id| !asked_ids.iter().any(|(i, _)| i == id))
            {
                asked_ids.push((id, text.to_string()));
                recorded.push(json!({ "id": id, "text": text, "ask": q }));
                continue;
            }
        }
        let before = ctx.store.comments(&run.issue_id)?;
        let open = unanswered_questions(&before);
        let earlier = dialog_ids_asking(ctx, &run.issue_id, text)?;
        let asked = ctx.store.add_comment(&NewComment {
            issue_id: run.issue_id.clone(),
            author: author.clone(),
            kind: CommentType::Question,
            to_lane: LANE_HUMAN.to_string(),
            body,
            reply_to: None,
        })?;
        for old in before.iter().filter(|c| {
            open.contains(&c.id)
                && c.author == author
                && (c.body.trim() == text.trim() || earlier.contains(&c.id))
        }) {
            let closed = ctx.store.add_comment(&NewComment {
                issue_id: run.issue_id.clone(),
                author: LANE_ORCHESTRATOR.to_string(),
                kind: CommentType::Answer,
                to_lane: run.issue_id.to_string(),
                body: format!(
                    "asked again in the dialog, recorded with its options as #{}",
                    asked.id
                ),
                reply_to: Some(old.id),
            })?;
            // bookkeeping, nothing to type into the pane
            note_sent(ctx, run, closed.id)?;
        }
        asked_ids.push((asked.id, text.to_string()));
        recorded.push(if held {
            json!({ "id": asked.id, "text": text, "ask": q })
        } else {
            json!({ "id": asked.id, "text": text })
        });
    }
    let mut payload = json!({ "tool_use_id": input["tool_use_id"], "questions": recorded });
    if held {
        payload["mode"] = HELD.into();
        // before the event: the loop must never see held questions without a waiting hook
        hold_mark(&ctx.root, run);
    }
    ctx.store.append_event(&NewEvent {
        kind: DIALOG_ASKED.into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some("hook".into()),
        payload,
    })?;
    Ok(asked_ids)
}

/// The record of exactly the question `q` that klobuk held on `id` and whose answer no session has got.
fn taken_over(ctx: &Ctx, id: &IssueId, q: &Value) -> Result<Option<i64>, AppError> {
    let comments = ctx.store.comments(id)?;
    let delivered = delivered_answers(&ctx.store, id)?;
    let open = unanswered_questions(&comments);
    Ok(held_ids_asking(ctx, id, q)?
        .into_iter()
        .rev()
        .find(|c| match answer_of(&comments, *c) {
            Some(a) => !delivered.contains(&a.id),
            None => open.contains(c),
        }))
}

/// How often the waiting hook looks for the answers, renews its mark and notes that the session lives.
const ASK_POLL: Duration = Duration::from_millis(500);
const ASK_MARK_EVERY: Duration = Duration::from_secs(5);
const ASK_SEEN_EVERY: Duration = Duration::from_secs(30);
/// Replaces the milliseconds of a minute of `question_wait_minutes`, so a test need not wait minutes.
const ENV_TEST_MINUTE_MS: &str = "KLOBUK_TEST_MINUTE_MS";

/// How long a waiting hook waits for `minutes` of the config; `None` (for `0`) as long as it takes.
fn wait_limit(minutes: u64) -> Option<Duration> {
    let minute = std::env::var(ENV_TEST_MINUTE_MS)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60_000);
    (minutes > 0).then(|| Duration::from_millis(minutes.saturating_mul(minute)))
}

/// `[worker] questions = "klobuk"`: records the questions, waits until each has an ANSWER in the store
/// and hands the answers back as the input of the tool, which then draws no window. Nothing of the
/// pane or of the runtime is asked. No transaction is held while it waits.
fn ask_in_klobuk(ctx: &Ctx, run: &Run, input: &Value) -> Result<String, AppError> {
    let asked = record_dialog(ctx, run, input, true)?;
    let Some((newest, _)) = asked.last() else {
        return Ok(String::new());
    };
    let minutes = ctx.config.worker.question_wait_minutes;
    let limit = wait_limit(minutes);
    let started = Instant::now();
    let (mut marked, mut seen) = (started, started);
    let mut waiting = false;
    let answers = loop {
        // a store that is busy or briefly unreadable must not end the wait: that would draw the window
        match look_for_answers(ctx, run, &asked) {
            Ok(Some(answers)) => break Some(answers),
            Ok(None) if !waiting => match mark_waiting(&ctx.store, run, *newest) {
                Ok(_) => waiting = true,
                Err(e) => eprintln!("klobuk hook: {} (retried)", e.message),
            },
            Ok(None) => {}
            Err(e) => eprintln!("klobuk hook: {} (retried)", e.message),
        }
        if limit.is_some_and(|l| started.elapsed() >= l) {
            break None;
        }
        if marked.elapsed() >= ASK_MARK_EVERY {
            marked = Instant::now();
            hold_mark(&ctx.root, run);
            note_alive(&ctx.root, run);
        }
        if seen.elapsed() >= ASK_SEEN_EVERY {
            seen = Instant::now();
            let patch = RunPatch {
                last_seen_at: Some(now_rfc3339()),
                ..RunPatch::default()
            };
            if let Err(e) = ctx.store.update_run(&run.id, &patch) {
                eprintln!("klobuk hook: {e} (retried)");
            }
        }
        std::thread::sleep(ASK_POLL);
    };
    ctx.store.append_event(&NewEvent {
        kind: DIALOG_RETURNED.into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some("hook".into()),
        payload: json!({ "tool_use_id": input["tool_use_id"] }),
    })?;
    let Some(answers) = answers else {
        hold_release(&ctx.root, run);
        let next = if answers_are_typed(ctx, run)? {
            "klobuk sends you the answers when they are there. Commit what you have (explicit paths), do not ask again and end your turn now."
        } else {
            "this run is over or its issue is not in progress, so klobuk will not type a later answer into this session: do not ask again and end your turn now."
        };
        return Ok(deny(&format!(
            "klobuk: the owner has not answered within {minutes} min. The questions stay open, and {next}"
        )));
    };
    let mut tool_input = input["tool_input"].clone();
    let mut given = serde_json::Map::new();
    for ((_, text), answer) in asked.iter().zip(&answers) {
        grant_scope(&ctx.store, &run.issue_id, text, &answer.body)?;
        note_sent(ctx, run, answer.id)?;
        given.insert(text.clone(), Value::String(answer.body.clone()));
    }
    tool_input["answers"] = Value::Object(given);
    // after `note_sent`: without the mark the loop types every answer no session has got
    hold_release(&ctx.root, run);
    let now = ctx.store.get_run(&run.id)?.unwrap_or_else(|| run.clone());
    if now.state == RunState::Blocked {
        ctx.store.update_run(
            &run.id,
            &RunPatch {
                state: Some(RunState::Working),
                exit_reason: Some("resumed after the owner answered".into()),
                last_seen_at: Some(now_rfc3339()),
                ..RunPatch::default()
            },
        )?;
    }
    mark_dialogs_read(ctx, run)?;
    Ok(json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "updatedInput": tool_input
        }
    })
    .to_string())
}

/// Whether the loop types a late answer into the session of `run`: it does so only for the active
/// run of an issue in progress.
fn answers_are_typed(ctx: &Ctx, run: &Run) -> Result<bool, AppError> {
    let over = ctx.store.get_run(&run.id)?.is_none_or(|r| r.state.is_terminal());
    let issue = ctx.store.get_issue(&run.issue_id)?;
    Ok(!over && issue.is_some_and(|i| i.status == Status::InProgress))
}

/// The answer of every question of `asked`, in its order; `None` while one is missing.
fn look_for_answers(ctx: &Ctx, run: &Run, asked: &[(i64, String)]) -> Result<Option<Vec<Comment>>, AppError> {
    let comments = ctx.store.comments(&run.issue_id)?;
    Ok(asked
        .iter()
        .map(|(id, _)| answer_of(&comments, *id).cloned())
        .collect())
}

/// The read cursor is per issue: it moves only when no dialog question, of this call or of another
/// one still pending, waits for the human.
fn mark_dialogs_read(ctx: &Ctx, run: &Run) -> Result<(), AppError> {
    let open = unanswered_questions(&ctx.store.comments(&run.issue_id)?);
    if dialog_ids(ctx, &run.issue_id)?
        .iter()
        .all(|id| !open.contains(id))
    {
        ctx.store.mark_read(LANE_HUMAN, &run.issue_id)?;
    }
    Ok(())
}

/// A store that fails for this long ends the wait of a permission request: no answer can arrive.
const PERMISSION_STORE_PATIENCE: Duration = Duration::from_secs(30);

/// `PermissionRequest`: records the call the session asks permission for and waits for the owner's
/// answer. No output is "no decision": Claude Code then asks in its own prompt. Deny rules are
/// evaluated by Claude Code before any hook and are not this hook's to lift, so an allow carries
/// nothing that changes the input or the rules of the session.
fn permission(ctx: &Ctx, run: &Run, input: &Value) -> Result<String, AppError> {
    let Some(tool) = input["tool_name"].as_str() else {
        return Ok(String::new());
    };
    // these two ask the user something themselves; the run that is over has nobody to ask for
    if matches!(tool, "AskUserQuestion" | "ExitPlanMode") || run.state.is_terminal() {
        return Ok(String::new());
    }
    let asked = ctx
        .store
        .request_permission(&run.id, tool, &input["tool_input"].to_string())?;
    let limit = wait_limit(ctx.config.worker.permission_wait_minutes);
    let started = Instant::now();
    let (mut marked, mut seen, mut read_at) = (started, started, started);
    let mut settled = asked;
    while settled.state == PermissionState::Pending {
        if limit.is_some_and(|l| started.elapsed() >= l) {
            // closes only a request still pending: an answer given in this instant counts
            ctx.store.close_permission(settled.id)?;
            settled = ctx.store.permission(settled.id)?.unwrap_or(settled);
            break;
        }
        std::thread::sleep(ASK_POLL);
        match ctx.store.permission(settled.id) {
            Ok(Some(now)) => {
                settled = now;
                read_at = Instant::now();
            }
            Ok(None) => return Ok(String::new()),
            Err(e) if read_at.elapsed() >= PERMISSION_STORE_PATIENCE => return Err(e.into()),
            Err(e) => eprintln!("klobuk hook: {e} (retried)"),
        }
        if marked.elapsed() >= ASK_MARK_EVERY {
            marked = Instant::now();
            note_alive(&ctx.root, run);
            if let Err(e) = ctx.store.touch_permission(settled.id) {
                eprintln!("klobuk hook: {e} (retried)");
            }
        }
        if seen.elapsed() >= ASK_SEEN_EVERY {
            seen = Instant::now();
            let patch = RunPatch {
                last_seen_at: Some(now_rfc3339()),
                ..RunPatch::default()
            };
            if let Err(e) = ctx.store.update_run(&run.id, &patch) {
                eprintln!("klobuk hook: {e} (retried)");
            }
        }
    }
    let decision = match settled.state {
        PermissionState::Allowed | PermissionState::AllowedRun => json!({ "behavior": "allow" }),
        PermissionState::Denied => json!({
            "behavior": "deny",
            "message": format!(
                "klobuk: the owner denied this call: {}",
                settled.reason.unwrap_or_default()
            )
        }),
        PermissionState::Pending | PermissionState::Unanswered => return Ok(String::new()),
    };
    Ok(json!({
        "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": decision }
    })
    .to_string())
}

/// The request of a call that ran, or of an interrupted turn, waits for nobody any more: it was
/// answered in the session's own prompt, or its hook is gone.
fn settle_requests(ctx: &Ctx, run: &Run, call: Option<&Value>) -> Result<(), AppError> {
    // a read first: every tool call comes here, and almost none has a request waiting
    if ctx
        .store
        .pending_permissions()?
        .iter()
        .all(|p| p.run_id != run.id)
    {
        return Ok(());
    }
    let call = call.and_then(|i| Some((i["tool_name"].as_str()?, i["tool_input"].to_string())));
    ctx.store
        .close_permissions(&run.id, call.as_ref().map(|(t, i)| (*t, i.as_str())))?;
    Ok(())
}

/// The owner interrupted the turn (Esc): a dialog that was open is closed without a choice.
fn record_interrupt(ctx: &Ctx, run: &Run) -> Result<(), AppError> {
    // Esc ends a waiting hook with it
    hold_release(&ctx.root, run);
    settle_requests(ctx, run, None)?;
    if dialog_record(&ctx.store, run)? != DialogRecord::Open {
        return Ok(());
    }
    ctx.store.append_event(&NewEvent {
        kind: DIALOG_CLOSED.into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some("hook".into()),
        payload: json!({ "ids": open_dialog_questions(&ctx.store, run)?, "interrupted": true }),
    })?;
    Ok(())
}

/// The ANSWER of each recorded question, once the dialog returned: the chosen label(s) or the typed
/// text, however it was given. A granted `SCOPE:` request extends the scope as the human lane. A
/// question the dialog left without a choice stays open.
fn record_answers(ctx: &Ctx, run: &Run, input: &Value) -> Result<(), AppError> {
    let Some(asked) = dialog_call(ctx, run, &input["tool_use_id"])? else {
        return Ok(());
    };
    ctx.store.append_event(&NewEvent {
        kind: DIALOG_RETURNED.into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some("hook".into()),
        payload: json!({ "tool_use_id": input["tool_use_id"] }),
    })?;
    let response = &input["tool_response"];
    let typed = response["response"].as_str().filter(|s| !s.trim().is_empty());
    let mut unanswered = Vec::new();
    for q in asked.payload["questions"].as_array().into_iter().flatten() {
        let (Some(id), Some(text)) = (q["id"].as_i64(), q["text"].as_str()) else {
            continue;
        };
        let chosen = match &response["answers"][text] {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Array(a) if !a.is_empty() => {
                Some(a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", "))
            }
            _ => typed.map(str::to_string),
        };
        // no choice for it (the dialog closed by itself): the hook will never answer this one
        let Some(chosen) = chosen else {
            let answered = ctx
                .store
                .comments(&run.issue_id)?
                .iter()
                .any(|c| c.kind == CommentType::Answer && c.reply_to == Some(id));
            if !answered {
                unanswered.push(id);
            }
            continue;
        };
        // the grant first: a record answered elsewhere meanwhile does not take it back
        let grant = dialog_grant(text, &chosen);
        grant_scope(&ctx.store, &run.issue_id, text, &chosen)?;
        let comments = ctx.store.comments(&run.issue_id)?;
        if comments
            .iter()
            .any(|c| c.kind == CommentType::Answer && c.reply_to == Some(id))
        {
            continue;
        }
        // one ANSWER per question: `klobuk issue scope add` would answer every open request at once
        let body = match grant {
            Some(globs) => format!("scope extended: {}", globs.join(", ")),
            None => chosen,
        };
        let answer = ctx.store.add_comment(&NewComment {
            issue_id: run.issue_id.clone(),
            author: LANE_HUMAN.to_string(),
            kind: CommentType::Answer,
            to_lane: run.issue_id.to_string(),
            body,
            reply_to: Some(id),
        })?;
        // the dialog has returned it to the session
        note_sent(ctx, run, answer.id)?;
    }
    if !unanswered.is_empty() {
        ctx.store.append_event(&NewEvent {
            kind: DIALOG_CLOSED.into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some("hook".into()),
            payload: json!({ "ids": unanswered }),
        })?;
    }
    mark_dialogs_read(ctx, run)
}

fn note_sent(ctx: &Ctx, run: &Run, comment: i64) -> Result<(), AppError> {
    ctx.store.append_event(&NewEvent {
        kind: ANSWER_SENT.into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some("hook".into()),
        payload: json!({ "comment_id": comment }),
    })?;
    Ok(())
}

fn blocker(ctx: &Ctx, run: &Run, body: String) -> Result<(), AppError> {
    ctx.store.add_comment(&NewComment {
        issue_id: run.issue_id.clone(),
        author: LANE_ORCHESTRATOR.to_string(),
        kind: CommentType::Blocker,
        to_lane: LANE_HUMAN.to_string(),
        body,
        reply_to: None,
    })?;
    Ok(())
}

fn post_tool(ctx: &Ctx, run: &Run, input: &Value) -> Result<String, AppError> {
    // a failure here must not stop the counting below
    if let Err(e) = settle_requests(ctx, run, Some(input)) {
        eprintln!("klobuk hook: {} (ignored)", e.message);
    }
    let session = input
        .get("session_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let transcript = input
        .get("transcript_path")
        .and_then(Value::as_str)
        .map(str::to_string);
    let tool_calls = run.tool_calls + 1;
    let mut patch = RunPatch {
        tool_calls: Some(tool_calls),
        last_seen_at: Some(now_rfc3339()),
        claude_session_id: run.claude_session_id.clone().or(session),
        transcript_path: run.transcript_path.clone().or(transcript),
        ..RunPatch::default()
    };
    let cap = ctx.config.worker.max_tool_calls as i64;
    let trip = cap > 0 && tool_calls > cap && run.state != RunState::OverBudget;
    if trip {
        patch.state = Some(RunState::OverBudget);
        patch.exit_reason = Some(format!("max_tool_calls {cap} exceeded"));
    }
    ctx.store.update_run(&run.id, &patch)?;
    if trip {
        let msg = format!(
            "Run {} for {} exceeded max_tool_calls ({cap}). Worker is now denied further edits; review the pane and \
             either `klobuk run reply {}` with guidance or `klobuk run abort {}`.",
            run.id, run.issue_id, run.issue_id, run.issue_id
        );
        blocker(ctx, run, msg)?;
        let issue = ctx
            .store
            .get_issue(&run.issue_id)?
            .ok_or_else(|| AppError::not_found("issue of run"))?;
        let reason = if issue.kind == IssueType::Review {
            format!(
                "klobuk: tool-call cap ({cap}) reached for {}. Stop reviewing and end your turn now without posting a DECISION, although your brief asks for one: an unfinished review must not merge anything. The owner has been told and decides what happens next.",
                run.issue_id
            )
        } else {
            format!(
                "klobuk: tool-call cap ({cap}) reached for {id}. Stop working on the task: every further file edit is refused, the report included. Do not change files any other way and do not run `issue finish`. Stop anything you started that is still running, commit what is already changed (explicit paths), post `{klobuk} issue comment {id} --type STATUS --to human --body \"...\"` saying what is done and what is left, then end your turn. The owner decides what happens next.",
                id = run.issue_id,
                klobuk = klobuk_cmd(),
            )
        };
        return Ok(block(&reason));
    }
    Ok(String::new())
}

fn stop(ctx: &Ctx, run: &Run, input: &Value) -> Result<String, AppError> {
    let active = input
        .get("stop_hook_active")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let last = input
        .get("last_assistant_message")
        .and_then(Value::as_str)
        .unwrap_or("");
    ctx.store.append_event(&NewEvent {
        kind: RUN_STOP.into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some("hook".into()),
        payload: json!({
            "stop_hook_active": active,
            "last_assistant_message": last,
            WAITS_FOR_OWN_WORK: waits_for_own_work(input),
        }),
    })?;
    ctx.store.update_run(
        &run.id,
        &RunPatch {
            last_seen_at: Some(now_rfc3339()),
            ..RunPatch::default()
        },
    )?;
    let issue = ctx
        .store
        .get_issue(&run.issue_id)?
        .ok_or_else(|| AppError::not_found("issue of run"))?;
    // a worker that asked the human may stop: the factory shows it as waiting for the owner
    let asked = owner_ask(run, &ctx.store.comments(&run.issue_id)?).is_some()
        || !held_questions(&ctx.store, run)?.is_empty();
    if asked
        || issue.status == Status::InReview
        || active
        || matches!(run.state, RunState::OverBudget | RunState::Aborted)
    {
        return Ok(String::new());
    }
    let report = format!(".factory/runs/{}/report.md", run.issue_id);
    let id = &run.issue_id;
    let klobuk = klobuk_cmd();
    let reason = match running_tasks(input) {
        Some(tasks) => format!(
            "klobuk: {id} is not finished and something you started is still running: {tasks}. Do not end your turn while it runs and do not start it a second time: wait for it in the foreground, as \"Running commands\" in your brief describes. If it can never end by itself (a server, a watcher), stop it. Then commit, write the report and run `{klobuk} issue finish {id} --report {report}`, as \"Finish ritual\" in your brief says."
        ),
        None => format!(
            "klobuk: {id} is not finished yet. Once every command you started has ended, commit everything (`git status` clean), write the report to `{report}` under the headings \"Finish ritual\" in your brief gives, and run `{klobuk} issue finish {id} --report {report}`. If you cannot finish without a decision from the owner, ask in your question dialog (AskUserQuestion in Claude Code) as \"Asking the owner\" says. Only when there is nothing to ask, such as a broken tool or machine, post `{klobuk} issue comment {id} --type BLOCKER --to human --body \"...\"` and end your turn."
        ),
    };
    Ok(block(&reason))
}

/// Whether the input names a background task or a scheduled wake-up of the session still to come.
/// A Claude Code that sends neither field names none: its worker counts as having left the work, which
/// costs one wrong `stalled` that the next turn takes back, rather than a queue that waits for ever.
fn waits_for_own_work(input: &Value) -> bool {
    ["background_tasks", "session_crons"]
        .iter()
        .any(|key| input[*key].as_array().is_some_and(|a| !a.is_empty()))
}

/// The first few of the input's `background_tasks` (what the session started and still runs), `None`
/// when there are none. A task is named by its command, else its description, else its type.
fn running_tasks(input: &Value) -> Option<String> {
    let tasks = input.get("background_tasks")?.as_array()?;
    let names: Vec<String> = tasks
        .iter()
        .take(TASKS_NAMED)
        .map(|task| {
            let name = ["command", "description", "type"]
                .iter()
                .filter_map(|key| task.get(*key).and_then(Value::as_str))
                .find(|s| !s.trim().is_empty())
                .unwrap_or("background task");
            // the home directory first: a cut path would no longer be recognised
            let line = without_home(&name.split_whitespace().collect::<Vec<_>>().join(" "));
            if line.chars().count() > TASK_CHARS {
                let head: String = line.chars().take(TASK_CHARS - 1).collect();
                format!("`{head}…`")
            } else {
                format!("`{line}`")
            }
        })
        .collect();
    (!names.is_empty()).then(|| names.join(", "))
}

/// The cost of the run when its session reports `reported`. A process that was killed saved no total
/// (or an old one), so a reopened session counts from below the stored cost: the first status line after
/// a reopening fixes what it is short of, and every later one adds that.
fn since_reopening(ctx: &Ctx, run: &Run, reported: f64) -> Result<f64, AppError> {
    let Some(began) = ctx.store.last_run_event(&run.id, REOPENING)? else {
        return Ok(reported);
    };
    let known = ctx
        .store
        .last_run_event(&run.id, COST_OFFSET)?
        .filter(|e| e.seq > began.seq)
        .and_then(|e| e.payload["usd"].as_f64());
    if let Some(offset) = known {
        return Ok(reported + offset);
    }
    let offset = (run.cost_usd - reported).max(0.0);
    ctx.store.append_event(&NewEvent {
        kind: COST_OFFSET.into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some("hook".into()),
        payload: json!({ "usd": offset }),
    })?;
    Ok(reported + offset)
}

pub(crate) fn status(ctx: &Ctx, run: &Run, input: &Value) -> Result<String, AppError> {
    let cost = input
        .pointer("/cost/total_cost_usd")
        .and_then(Value::as_f64)
        .map(|reported| since_reopening(ctx, run, reported))
        .transpose()?;
    let inp = input
        .pointer("/context_window/total_input_tokens")
        .and_then(Value::as_i64);
    let outp = input
        .pointer("/context_window/total_output_tokens")
        .and_then(Value::as_i64);
    // the status line also runs on a timer (`refreshInterval`) while a session only waits: it counts as a
    // sign of life only when the session has spent something since the last one
    let spent = cost.is_some_and(|c| c != run.cost_usd)
        || inp.is_some_and(|n| n != run.input_tokens)
        || outp.is_some_and(|n| n != run.output_tokens);
    let mut patch = RunPatch {
        cost_usd: cost,
        input_tokens: inp,
        output_tokens: outp,
        last_seen_at: spent.then(now_rfc3339),
        ..RunPatch::default()
    };
    let cost_now = cost.unwrap_or(run.cost_usd);
    let over = run.budget_usd.map(|b| cost_now > b).unwrap_or(false);
    // the first status line past this budget: one BLOCKER for each such crossing, whatever the state did
    // in between. A raise lifts the budget to the stored cost or above, so the next crossing counts again.
    let crossed = over && run.budget_usd.is_some_and(|b| run.cost_usd <= b);
    // after the crossing only a `working` run is stopped again: one that is finishing, verifying or over
    // stays where it is
    let trip = run.state != RunState::OverBudget && (crossed || (over && run.state == RunState::Working));
    if trip {
        patch.state = Some(RunState::OverBudget);
        patch.exit_reason = Some(format!(
            "budget ${:.2} exceeded (${cost_now:.2})",
            run.budget_usd.unwrap_or(0.0)
        ));
    }
    ctx.store.update_run(&run.id, &patch)?;
    if crossed {
        blocker(
            ctx,
            run,
            format!(
                "Run {} for {} is over budget: ${cost_now:.2} > ${:.2}. Further edits are denied; continue with \
                 `klobuk run budget {id} <usd>` (raise it, the worker keeps its context), \
                 `klobuk run reply --budget <usd> {id} \"<guidance>\"` (raise it and send guidance in one step) \
                 or stop it with `klobuk run abort {id}`.",
                run.id,
                run.issue_id,
                run.budget_usd.unwrap_or(0.0),
                id = run.issue_id,
            ),
        )?;
    }
    let flag = if over || run.state == RunState::OverBudget {
        " OVER BUDGET"
    } else {
        ""
    };
    Ok(format!(
        "klobuk {} ${cost_now:.2}/{} tool_calls {}{flag}",
        run.issue_id,
        run.budget_usd
            .map(|b| format!("${b:.2}"))
            .unwrap_or_else(|| "-".into()),
        run.tool_calls
    ))
}
