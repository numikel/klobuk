//! `klobuk hook pre-tool|post-tool|stop|status` — Claude Code hooks run inside a worker session.
//!
//! Contract (verified live, see memory `asf-herdr-cli-facts`): JSON on stdin, decisions as JSON on
//! stdout with exit 0. A hook that cannot find its run context, or hits an internal error, prints
//! nothing on stdout and exits 0: the factory must never wedge a session by accident.

use std::io::Read;
use std::path::{Path, PathBuf};

use globset::{Glob, GlobSetBuilder};
use klobuk_core::run::{owner_ask, ANSWER_SENT, DIALOG_ASKED, DIALOG_CLOSED};
use klobuk_core::*;
use serde_json::{json, Value};

use crate::cli::{Cli, HookCmd};
use crate::ctx::{limits_path, record_status, Ctx, ENV_ISSUE};
use crate::output::{AppError, Rendered};
use crate::tui::snapshot::unanswered_questions;
use crate::worker::{dialog_call, dialog_grant, dialog_ids, note_alive};

pub const ENV_RUN: &str = "KLOBUK_RUN";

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
        HookCmd::PreTool if dialog => record_dialog(&ctx, &run, &input).map(|()| String::new()),
        HookCmd::PreTool => pre_tool(&ctx, &run, &input),
        HookCmd::PostTool => {
            if dialog {
                record_answers(&ctx, &run, &input)?;
            }
            post_tool(&ctx, &run, &input)
        }
        HookCmd::Stop => stop(&ctx, &run, &input),
        HookCmd::Status => status(&ctx, &run, &input),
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
        return Ok(deny(&format!(
            "klobuk: run {} {why}; stop and report via `klobuk issue comment`",
            run.id
        )));
    }
    let issue = ctx
        .store
        .get_issue(&run.issue_id)?
        .ok_or_else(|| AppError::not_found("issue of run"))?;
    let Some(rel) = relative_to_worktree(&ctx.root, &run.worktree, Path::new(file)) else {
        let reason = format!(
            "klobuk: `{file}` is outside the worktree `{}`; only edit files inside it",
            run.worktree
        );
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
        "klobuk: `{rel}` is outside the file scope of {id} ({scope}). Edit only files matching the scope; if the scope is \
         too narrow, ask with the AskUserQuestion tool: the question is `SCOPE: <path> because <reason>`, option 1 is \
         `Grant <path>` and option 2 refuses. A granted path is in the scope when the dialog returns.",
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

/// One QUESTION to the human per question of the dialog that is about to open. A record the worker
/// posted by hand with the same text is closed: the new one carries the options.
fn record_dialog(ctx: &Ctx, run: &Run, input: &Value) -> Result<(), AppError> {
    let Some(questions) = input.pointer("/tool_input/questions").and_then(Value::as_array) else {
        return Ok(());
    };
    let author = format!("agent:{}", run.issue_id);
    let mut recorded = Vec::new();
    for q in questions {
        let (Some(text), Some(body)) = (q["question"].as_str(), question_body(q)) else {
            continue;
        };
        let before = ctx.store.comments(&run.issue_id)?;
        let asked = ctx.store.add_comment(&NewComment {
            issue_id: run.issue_id.clone(),
            author: author.clone(),
            kind: CommentType::Question,
            to_lane: LANE_HUMAN.to_string(),
            body,
            reply_to: None,
        })?;
        for by_hand in before.iter().filter(|c| {
            c.kind == CommentType::Question
                && c.author == author
                && c.to_lane == LANE_HUMAN
                && c.resolved_at.is_none()
                && c.body.trim() == text.trim()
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
                reply_to: Some(by_hand.id),
            })?;
            // bookkeeping, nothing to type into the pane
            note_sent(ctx, run, closed.id)?;
        }
        recorded.push(json!({ "id": asked.id, "text": text }));
    }
    ctx.store.append_event(&NewEvent {
        kind: DIALOG_ASKED.into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some("hook".into()),
        payload: json!({ "tool_use_id": input["tool_use_id"], "questions": recorded }),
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
        if let Some(globs) = &grant {
            extend_scope(ctx, &run.issue_id, globs)?;
        }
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
    // the read cursor is per issue: it moves only when no dialog question, of this call or of another
    // one still pending, waits for the human
    let open = unanswered_questions(&ctx.store.comments(&run.issue_id)?);
    if dialog_ids(ctx, &run.issue_id)?
        .iter()
        .all(|id| !open.contains(id))
    {
        ctx.store.mark_read(LANE_HUMAN, &run.issue_id)?;
    }
    Ok(())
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

fn extend_scope(ctx: &Ctx, id: &IssueId, globs: &[String]) -> Result<(), AppError> {
    let issue = ctx
        .store
        .get_issue(id)?
        .ok_or_else(|| AppError::not_found("issue of run"))?;
    let mut scope = issue.file_scope;
    for g in globs {
        if !scope.contains(g) {
            scope.push(g.clone());
        }
    }
    ctx.store.update_issue(
        id,
        &IssuePatch {
            file_scope: Some(scope),
            ..IssuePatch::default()
        },
    )?;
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
        return Ok(block(&format!(
            "klobuk: tool-call cap ({cap}) reached for {}. Stop working, write a short STATUS comment with \
             `klobuk issue comment {} --type STATUS --to human --body \"...\"` and wait for the human.",
            run.issue_id, run.issue_id
        )));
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
        kind: "run.stop".into(),
        issue_id: Some(run.issue_id.clone()),
        run_id: Some(run.id.clone()),
        actor: Some("hook".into()),
        payload: json!({ "stop_hook_active": active, "last_assistant_message": last }),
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
    let asked = owner_ask(run, &ctx.store.comments(&run.issue_id)?).is_some();
    if asked
        || issue.status == Status::InReview
        || active
        || matches!(run.state, RunState::OverBudget | RunState::Aborted)
    {
        return Ok(String::new());
    }
    let report = format!(".factory/runs/{}/report.md", run.issue_id);
    Ok(block(&format!(
        "klobuk: before stopping, finish the ritual for {id}: make sure everything is committed (`git status` clean), \
         write the report to `{report}` (what changed, how verified, open questions) and run \
         `{klobuk} issue finish {id} --report {report}`. If you are blocked instead, post \
         `klobuk issue comment {id} --type BLOCKER --to human --body \"...\"` and then stop.",
        id = run.issue_id,
        klobuk = crate::ctx::klobuk_bin()
    )))
}

fn status(ctx: &Ctx, run: &Run, input: &Value) -> Result<String, AppError> {
    let cost = input.pointer("/cost/total_cost_usd").and_then(Value::as_f64);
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
