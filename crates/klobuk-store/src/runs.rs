//! Runs and merge queue persistence.

use klobuk_core::*;
use rusqlite::{params, Connection, OptionalExtension, Row};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::{append_event_tx, backend, resolve_blockers_tx, row, SqliteStore};

const RUN_COLS: &str = "id, issue_id, attempt, runtime, agent_name, workspace_id, pane_id, claude_session_id, transcript_path, \
     worktree, branch, base_sha, state, budget_usd, cost_usd, input_tokens, output_tokens, turns, tool_calls, exit_reason, \
     report_path, started_at, last_seen_at, finished_at, herdr_revision";

fn conv<E: std::error::Error + Send + Sync + 'static>(idx: usize, e: E) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e))
}

fn run_row(r: &Row<'_>) -> rusqlite::Result<Run> {
    let issue: String = r.get(1)?;
    let state: String = r.get(12)?;
    Ok(Run {
        id: r.get(0)?,
        issue_id: issue.parse().map_err(|e| conv(1, e))?,
        attempt: r.get(2)?,
        runtime: r.get(3)?,
        agent_name: r.get(4)?,
        workspace_id: r.get(5)?,
        pane_id: r.get(6)?,
        claude_session_id: r.get(7)?,
        transcript_path: r.get(8)?,
        worktree: r.get(9)?,
        branch: r.get(10)?,
        base_sha: r.get(11)?,
        state: state.parse().map_err(|e| conv(12, e))?,
        budget_usd: r.get(13)?,
        cost_usd: r.get(14)?,
        input_tokens: r.get::<_, Option<i64>>(15)?.unwrap_or(0),
        output_tokens: r.get::<_, Option<i64>>(16)?.unwrap_or(0),
        turns: r.get::<_, Option<i64>>(17)?.unwrap_or(0),
        tool_calls: r.get::<_, Option<i64>>(18)?.unwrap_or(0),
        exit_reason: r.get(19)?,
        report_path: r.get(20)?,
        started_at: r.get(21)?,
        last_seen_at: r.get(22)?,
        finished_at: r.get(23)?,
        herdr_revision: r.get(24)?,
    })
}

fn run_by_id(c: &Connection, id: &str) -> Result<Option<Run>, StoreError> {
    c.query_row(
        &format!("SELECT {RUN_COLS} FROM runs WHERE id = ?1"),
        params![id],
        run_row,
    )
    .optional()
    .map_err(backend)
}

fn require_run(c: &Connection, id: &str) -> Result<Run, StoreError> {
    run_by_id(c, id)?.ok_or_else(|| StoreError::NotFound(format!("run {id}")))
}

pub(crate) fn create_run(store: &SqliteStore, n: &NewRun) -> Result<Run, StoreError> {
    store.with_tx(|tx| {
        row::issue_by_id(tx, &n.issue_id)?.ok_or_else(|| StoreError::NotFound(format!("issue {}", n.issue_id)))?;
        let attempt: i64 = tx
            .query_row("SELECT count(*) + 1 FROM runs WHERE issue_id = ?1", params![n.issue_id.as_str()], |r| r.get(0))
            .map_err(backend)?;
        let id = ulid::Ulid::generate().to_string();
        let now = now_rfc3339();
        tx.execute(
            "INSERT INTO runs (id, issue_id, attempt, runtime, worktree, branch, base_sha, state, budget_usd, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'starting', ?8, ?9)",
            params![id, n.issue_id.as_str(), attempt, n.runtime, n.worktree, n.branch, n.base_sha, n.budget_usd, now],
        )
        .map_err(backend)?;
        append_event_tx(
            tx,
            &NewEvent {
                kind: "run.created".into(),
                issue_id: Some(n.issue_id.clone()),
                run_id: Some(id.clone()),
                actor: None,
                payload: serde_json::json!({ "attempt": attempt, "runtime": n.runtime }),
            },
        )?;
        // the queue item follows the run that does the work, not the one it was enqueued with
        tx.execute(
            "UPDATE merge_queue SET run_id = ?2 WHERE issue_id = ?1 AND state <> 'merged'",
            params![n.issue_id.as_str(), id],
        )
        .map_err(backend)?;
        require_run(tx, &id)
    })
}

pub(crate) fn update_run(store: &SqliteStore, id: &str, p: &RunPatch) -> Result<Run, StoreError> {
    store.with_tx(|tx| {
        let cur = require_run(tx, id)?;
        let state = p.state.unwrap_or(cur.state);
        tx.execute(
            "UPDATE runs SET state=?2, agent_name=?3, workspace_id=?4, pane_id=?5, claude_session_id=?6, transcript_path=?7,
             cost_usd=?8, input_tokens=?9, output_tokens=?10, turns=?11, tool_calls=?12, exit_reason=?13, report_path=?14,
             last_seen_at=?15, finished_at=?16, herdr_revision=?17 WHERE id=?1",
            params![
                id,
                state.as_str(),
                p.agent_name.clone().or(cur.agent_name),
                p.workspace_id.clone().or(cur.workspace_id),
                p.pane_id.clone().or(cur.pane_id),
                p.claude_session_id.clone().or(cur.claude_session_id),
                p.transcript_path.clone().or(cur.transcript_path),
                p.cost_usd.unwrap_or(cur.cost_usd),
                p.input_tokens.unwrap_or(cur.input_tokens),
                p.output_tokens.unwrap_or(cur.output_tokens),
                p.turns.unwrap_or(cur.turns),
                p.tool_calls.unwrap_or(cur.tool_calls),
                p.exit_reason.clone().or(cur.exit_reason),
                p.report_path.clone().or(cur.report_path),
                p.last_seen_at.clone().or(cur.last_seen_at),
                p.finished_at.clone().or(cur.finished_at),
                p.herdr_revision.or(cur.herdr_revision),
            ],
        )
        .map_err(backend)?;
        if state.is_terminal() {
            end_permissions(tx, id)?;
        }
        if state != cur.state {
            // the run goes on: what stopped it is history. One that only left its prompt may have done
            // so by itself, so what nobody has answered stays open
            match state {
                RunState::Finishing | RunState::Verifying | RunState::Succeeded => {
                    resolve_blockers_tx(tx, &cur.issue_id, None)?;
                }
                RunState::Working => {
                    let same_session = matches!(
                        cur.state,
                        RunState::Blocked | RunState::Stalled | RunState::OverBudget
                    );
                    resolve_blockers_tx(tx, &cur.issue_id, same_session.then_some(id))?;
                }
                _ => {}
            }
            append_event_tx(
                tx,
                &NewEvent {
                    kind: "run.state".into(),
                    issue_id: Some(cur.issue_id.clone()),
                    run_id: Some(id.to_string()),
                    actor: None,
                    payload: serde_json::json!({ "from": cur.state.as_str(), "to": state.as_str(), "reason": p.exit_reason }),
                },
            )?;
        }
        require_run(tx, id)
    })
}

impl SqliteStore {
    /// Sets the budget of run `id` to `usd` and returns the run as it was and as it is now.
    ///
    /// One IMMEDIATE transaction: the budget, the event `run.budget_raised` (old/new/actor) and, for a
    /// run in `over_budget`, the move back to `working` with `exit_reason` cleared (plus the usual
    /// `run.state` event). A run that the tool-call cap stopped (`tool_cap > 0` and `tool_calls` past it;
    /// `over_budget` too, but no budget fixes it) keeps its state and reason. A value below the run's
    /// cost is refused (`Validation`): the hook would trip it again on the next status line.
    // An inherent method, not an `IssueStore` one: the port lives in `klobuk-core`, outside this change.
    pub fn raise_run_budget(
        &self,
        id: &str,
        usd: f64,
        tool_cap: i64,
        actor: &str,
    ) -> Result<(Run, Run), StoreError> {
        self.with_tx(|tx| {
            let before = require_run(tx, id)?;
            if !usd.is_finite() || usd < before.cost_usd {
                return Err(StoreError::Validation(format!(
                    "budget ${usd:.2} is below the ${:.2} the run has already cost",
                    before.cost_usd
                )));
            }
            let cap_tripped = tool_cap > 0 && before.tool_calls > tool_cap;
            let back = before.state == RunState::OverBudget && !cap_tripped;
            let state = if back { RunState::Working } else { before.state };
            tx.execute(
                "UPDATE runs SET budget_usd=?2, state=?3, exit_reason=CASE WHEN ?4 THEN NULL ELSE exit_reason END WHERE id=?1",
                params![id, usd, state.as_str(), back],
            )
            .map_err(backend)?;
            let event = |kind: &str, payload: serde_json::Value| NewEvent {
                kind: kind.into(),
                issue_id: Some(before.issue_id.clone()),
                run_id: Some(id.to_string()),
                actor: Some(actor.to_string()),
                payload,
            };
            append_event_tx(
                tx,
                &event(
                    "run.budget_raised",
                    serde_json::json!({ "old": before.budget_usd, "new": usd, "state": state.as_str() }),
                ),
            )?;
            if back {
                resolve_blockers_tx(tx, &before.issue_id, Some(id))?;
                append_event_tx(
                    tx,
                    &event(
                        "run.state",
                        serde_json::json!({ "from": before.state.as_str(), "to": state.as_str(), "reason": null }),
                    ),
                )?;
            }
            Ok((before, require_run(tx, id)?))
        })
    }
}

pub(crate) fn get_run(store: &SqliteStore, id: &str) -> Result<Option<Run>, StoreError> {
    store.read(|c| run_by_id(c, id))
}

pub(crate) fn runs(
    store: &SqliteStore,
    issue: Option<&IssueId>,
    active_only: bool,
) -> Result<Vec<Run>, StoreError> {
    store.read(|c| {
        let mut sql = format!("SELECT {RUN_COLS} FROM runs WHERE 1=1");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(i) = issue {
            sql.push_str(" AND issue_id = ?");
            args.push(Box::new(i.as_str().to_string()));
        }
        if active_only {
            sql.push_str(" AND state NOT IN ('succeeded','failed','aborted')");
        }
        // `started_at` has second precision and ULIDs of one millisecond are random: `attempt` is the
        // per-issue monotonic tie-break, so the last row of an issue is always its newest run.
        sql.push_str(" ORDER BY started_at, attempt, id");
        let mut stmt = c.prepare(&sql).map_err(backend)?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
                run_row,
            )
            .map_err(backend)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(backend)
    })
}

const MERGE_COLS: &str = "id, issue_id, run_id, branch, state, attempts, head_sha, rebased_onto, pr_url, gate_results, last_error, \
     enqueued_at, updated_at";

fn merge_row(r: &Row<'_>) -> rusqlite::Result<MergeItem> {
    let issue: String = r.get(1)?;
    let state: String = r.get(4)?;
    let gates: Option<String> = r.get(9)?;
    Ok(MergeItem {
        id: r.get(0)?,
        issue_id: issue.parse().map_err(|e| conv(1, e))?,
        run_id: r.get(2)?,
        branch: r.get(3)?,
        state: state.parse().map_err(|e| conv(4, e))?,
        attempts: r.get(5)?,
        head_sha: r.get(6)?,
        rebased_onto: r.get(7)?,
        pr_url: r.get(8)?,
        gate_results: match gates {
            Some(s) => serde_json::from_str(&s).map_err(|e| conv(9, e))?,
            None => Vec::new(),
        },
        last_error: r.get(10)?,
        enqueued_at: r.get(11)?,
        updated_at: r.get(12)?,
    })
}

fn merge_by_id(c: &Connection, id: i64) -> Result<Option<MergeItem>, StoreError> {
    c.query_row(
        &format!("SELECT {MERGE_COLS} FROM merge_queue WHERE id = ?1"),
        params![id],
        merge_row,
    )
    .optional()
    .map_err(backend)
}

pub(crate) fn enqueue_merge(
    store: &SqliteStore,
    issue: &IssueId,
    run_id: Option<&str>,
    branch: &str,
) -> Result<MergeItem, StoreError> {
    store.with_tx(|tx| {
        row::issue_by_id(tx, issue)?.ok_or_else(|| StoreError::NotFound(format!("issue {issue}")))?;
        let existing: Option<(i64, String)> = tx
            .query_row("SELECT id, state FROM merge_queue WHERE issue_id = ?1", params![issue.as_str()], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()
            .map_err(backend)?;
        if let Some((id, state)) = existing {
            let st: MergeState = state.parse().map_err(|e: ParseEnumError| StoreError::Backend(e.to_string()))?;
            if !st.is_terminal() {
                return Err(StoreError::Conflict(format!("issue {issue} already queued (#{id}, {st})")));
            }
            // issue_id is UNIQUE: retire the old row so the issue can be queued again
            tx.execute("DELETE FROM merge_queue WHERE id = ?1", params![id]).map_err(backend)?;
        }
        let now = now_rfc3339();
        tx.execute(
            "INSERT INTO merge_queue (issue_id, run_id, branch, state, attempts, gate_results, enqueued_at, updated_at)
             VALUES (?1, ?2, ?3, 'queued', 0, '[]', ?4, ?4)",
            params![issue.as_str(), run_id, branch, now],
        )
        .map_err(backend)?;
        let id = tx.last_insert_rowid();
        resolve_blockers_tx(tx, issue, None)?;
        append_event_tx(
            tx,
            &NewEvent {
                kind: "merge.enqueued".into(),
                issue_id: Some(issue.clone()),
                run_id: run_id.map(str::to_string),
                actor: None,
                payload: serde_json::json!({ "merge_id": id, "branch": branch }),
            },
        )?;
        merge_by_id(tx, id)?.ok_or_else(|| StoreError::Backend("merge item vanished".into()))
    })
}

pub(crate) fn merge_queue(store: &SqliteStore) -> Result<Vec<MergeItem>, StoreError> {
    store.read(|c| {
        let mut stmt = c
            .prepare(&format!("SELECT {MERGE_COLS} FROM merge_queue ORDER BY id"))
            .map_err(backend)?;
        let rows = stmt.query_map([], merge_row).map_err(backend)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(backend)
    })
}

pub(crate) fn update_merge(store: &SqliteStore, id: i64, p: &MergePatch) -> Result<MergeItem, StoreError> {
    store.with_tx(|tx| {
        let cur = merge_by_id(tx, id)?.ok_or_else(|| StoreError::NotFound(format!("merge item #{id}")))?;
        let state = p.state.unwrap_or(cur.state);
        let gates = p.gate_results.clone().unwrap_or(cur.gate_results.clone());
        let last_error = p.last_error.clone().unwrap_or(cur.last_error.clone());
        tx.execute(
            "UPDATE merge_queue SET state=?2, attempts=?3, head_sha=?4, rebased_onto=?5, pr_url=?6, gate_results=?7,
             last_error=?8, updated_at=?9 WHERE id=?1",
            params![
                id,
                state.as_str(),
                p.attempts.unwrap_or(cur.attempts),
                p.head_sha.clone().or(cur.head_sha),
                p.rebased_onto.clone().or(cur.rebased_onto),
                p.pr_url.clone().or(cur.pr_url),
                serde_json::to_string(&gates).map_err(|e| StoreError::Backend(e.to_string()))?,
                last_error,
                now_rfc3339(),
            ],
        )
        .map_err(backend)?;
        if state != cur.state {
            if matches!(state, MergeState::Queued | MergeState::Merged) {
                resolve_blockers_tx(tx, &cur.issue_id, None)?;
            }
            append_event_tx(
                tx,
                &NewEvent {
                    kind: "merge.state".into(),
                    issue_id: Some(cur.issue_id.clone()),
                    run_id: cur.run_id.clone(),
                    actor: None,
                    payload: serde_json::json!({ "merge_id": id, "from": cur.state.as_str(), "to": state.as_str() }),
                },
            )?;
        }
        merge_by_id(tx, id)?.ok_or_else(|| StoreError::Backend("merge item vanished".into()))
    })
}

const VALIDATION_COLS: &str =
    "id, issue_id, run_id, kind, attempt, head, started_at, finished_at, ok, note, gates";

fn validation_row(r: &Row<'_>) -> rusqlite::Result<Validation> {
    let issue: String = r.get(1)?;
    let kind: String = r.get(3)?;
    let gates: String = r.get(10)?;
    Ok(Validation {
        id: r.get(0)?,
        issue_id: issue.parse().map_err(|e| conv(1, e))?,
        run_id: r.get(2)?,
        kind: kind.parse().map_err(|e| conv(3, e))?,
        attempt: r.get(4)?,
        head: r.get(5)?,
        started_at: r.get(6)?,
        finished_at: r.get(7)?,
        ok: r.get(8)?,
        note: r.get(9)?,
        gates: serde_json::from_str(&gates).map_err(|e| conv(10, e))?,
    })
}

pub(crate) fn record_validation(store: &SqliteStore, v: &NewValidation) -> Result<Validation, StoreError> {
    store.with_tx(|tx| {
        row::issue_by_id(tx, &v.issue_id)?
            .ok_or_else(|| StoreError::NotFound(format!("issue {}", v.issue_id)))?;
        let attempt = match v.attempt {
            Some(n) => n,
            None => tx
                .query_row(
                    "SELECT count(*) + 1 FROM validations WHERE issue_id = ?1 AND kind = ?2",
                    params![v.issue_id.as_str(), v.kind.as_str()],
                    |r| r.get(0),
                )
                .map_err(backend)?,
        };
        let gates = serde_json::to_string(&v.gates).map_err(|e| StoreError::Backend(e.to_string()))?;
        tx.execute(
            "INSERT INTO validations (issue_id, run_id, kind, attempt, head, started_at, finished_at, ok, note, gates)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                v.issue_id.as_str(),
                v.run_id,
                v.kind.as_str(),
                attempt,
                v.head,
                v.started_at,
                now_rfc3339(),
                v.ok,
                v.note,
                gates,
            ],
        )
        .map_err(backend)?;
        let id = tx.last_insert_rowid();
        append_event_tx(
            tx,
            &NewEvent {
                kind: "validation.recorded".into(),
                issue_id: Some(v.issue_id.clone()),
                run_id: v.run_id.clone(),
                actor: None,
                payload: serde_json::json!({ "id": id, "kind": v.kind.as_str(), "attempt": attempt, "ok": v.ok }),
            },
        )?;
        tx.query_row(
            &format!("SELECT {VALIDATION_COLS} FROM validations WHERE id = ?1"),
            params![id],
            validation_row,
        )
        .map_err(backend)
    })
}

pub(crate) fn validations(
    store: &SqliteStore,
    issue: Option<&IssueId>,
) -> Result<Vec<Validation>, StoreError> {
    store.read(|c| {
        let mut stmt = c
            .prepare(&format!(
                "SELECT {VALIDATION_COLS} FROM validations WHERE ?1 IS NULL OR issue_id = ?1 ORDER BY id DESC"
            ))
            .map_err(backend)?;
        let rows = stmt
            .query_map(params![issue.map(IssueId::as_str)], validation_row)
            .map_err(backend)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(backend)
    })
}

const PERMISSION_COLS: &str =
    "id, issue_id, run_id, tool, input, state, reason, covered_by, asked_at, settled_at";

fn permission_row(r: &Row<'_>) -> rusqlite::Result<Permission> {
    let issue: String = r.get(1)?;
    let state: String = r.get(5)?;
    Ok(Permission {
        id: r.get(0)?,
        issue_id: issue.parse().map_err(|e| conv(1, e))?,
        run_id: r.get(2)?,
        tool: r.get(3)?,
        input: r.get(4)?,
        state: state.parse().map_err(|e| conv(5, e))?,
        reason: r.get(6)?,
        covered_by: r.get(7)?,
        asked_at: r.get(8)?,
        settled_at: r.get(9)?,
    })
}

fn permission_by_id(c: &Connection, id: i64) -> Result<Option<Permission>, StoreError> {
    c.query_row(
        &format!("SELECT {PERMISSION_COLS} FROM permissions WHERE id = ?1"),
        params![id],
        permission_row,
    )
    .optional()
    .map_err(backend)
}

/// The requests of `run_id` for `tool` in `state` that are the same call as `input`
/// ([`permission_key`]), oldest first.
fn same_calls(
    c: &Connection,
    run_id: &str,
    tool: &str,
    input: &str,
    state: PermissionState,
) -> Result<Vec<i64>, StoreError> {
    let key = permission_key(tool, input);
    let mut stmt = c
        .prepare(
            "SELECT id, input FROM permissions WHERE run_id = ?1 AND tool = ?2 AND state = ?3 ORDER BY id",
        )
        .map_err(backend)?;
    let rows = stmt
        .query_map(params![run_id, tool, state.as_str()], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(backend)?;
    let all = rows.collect::<Result<Vec<_>, _>>().map_err(backend)?;
    Ok(all
        .into_iter()
        .filter(|(_, other)| permission_key(tool, other) == key)
        .map(|(id, _)| id)
        .collect())
}

fn require_permission(c: &Connection, id: i64) -> Result<Permission, StoreError> {
    permission_by_id(c, id)?.ok_or_else(|| StoreError::NotFound(format!("permission request #{id}")))
}

/// Whether the hook of a request seen last at `seen_at` can still take an answer.
fn hook_waits(seen_at: &str) -> bool {
    OffsetDateTime::parse(seen_at, &Rfc3339)
        .is_ok_and(|t| (OffsetDateTime::now_utc() - t).whole_seconds() <= PERMISSION_STALE_S)
}

/// A run that ended keeps neither grants nor waiting requests: a run sent back keeps its id. The
/// `permission.answered` event still says what a grant was.
fn end_permissions(c: &Connection, run_id: &str) -> Result<(), StoreError> {
    c.execute(
        "UPDATE permissions SET state = CASE state WHEN 'pending' THEN 'unanswered' ELSE 'allowed' END,
         settled_at = COALESCE(settled_at, ?2) WHERE run_id = ?1 AND state IN ('pending','allowed_run')",
        params![run_id, now_rfc3339()],
    )
    .map_err(backend)?;
    Ok(())
}

pub(crate) fn request_permission(
    store: &SqliteStore,
    run_id: &str,
    tool: &str,
    input: &str,
) -> Result<Permission, StoreError> {
    store.with_tx(|tx| {
        let run = require_run(tx, run_id)?;
        let grant: Option<i64> = if run.state.is_terminal() {
            None
        } else {
            same_calls(tx, run_id, tool, input, PermissionState::AllowedRun)?
                .first()
                .copied()
        };
        let state = if grant.is_some() { PermissionState::Allowed } else { PermissionState::Pending };
        let now = now_rfc3339();
        tx.execute(
            "INSERT INTO permissions (issue_id, run_id, tool, input, state, covered_by, asked_at, seen_at, settled_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, CASE WHEN ?6 IS NULL THEN NULL ELSE ?7 END)",
            params![run.issue_id.as_str(), run_id, tool, input, state.as_str(), grant, now],
        )
        .map_err(backend)?;
        let id = tx.last_insert_rowid();
        append_event_tx(
            tx,
            &NewEvent {
                kind: PERMISSION_ASKED.into(),
                issue_id: Some(run.issue_id.clone()),
                run_id: Some(run_id.to_string()),
                actor: Some("hook".into()),
                payload: serde_json::json!({ "id": id, "tool": tool, "state": state.as_str() }),
            },
        )?;
        require_permission(tx, id)
    })
}

pub(crate) fn permission(store: &SqliteStore, id: i64) -> Result<Option<Permission>, StoreError> {
    store.read(|c| permission_by_id(c, id))
}

pub(crate) fn pending_permissions(store: &SqliteStore) -> Result<Vec<Permission>, StoreError> {
    store.read(|c| {
        let mut stmt = c
            .prepare(&format!(
                "SELECT {PERMISSION_COLS}, seen_at FROM permissions WHERE state = 'pending' AND run_id IN
                 (SELECT id FROM runs WHERE state NOT IN ('succeeded','failed','aborted')) ORDER BY id"
            ))
            .map_err(backend)?;
        let rows = stmt
            .query_map([], |r| Ok((permission_row(r)?, r.get::<_, String>(10)?)))
            .map_err(backend)?;
        let all = rows.collect::<Result<Vec<_>, _>>().map_err(backend)?;
        Ok(all
            .into_iter()
            .filter(|(_, seen)| hook_waits(seen))
            .map(|(p, _)| p)
            .collect())
    })
}

pub(crate) fn answer_permission(
    store: &SqliteStore,
    id: i64,
    answer: &PermissionAnswer,
    actor: &str,
) -> Result<Permission, StoreError> {
    let (state, reason) = match answer {
        PermissionAnswer::Once => (PermissionState::Allowed, None),
        PermissionAnswer::ForRun => (PermissionState::AllowedRun, None),
        PermissionAnswer::Deny(why) if why.trim().is_empty() => {
            return Err(StoreError::Validation("a denial needs a reason".into()))
        }
        PermissionAnswer::Deny(why) => (PermissionState::Denied, Some(why.trim())),
    };
    store.with_tx(|tx| {
        let p = require_permission(tx, id)?;
        let seen: String = tx
            .query_row(
                "SELECT seen_at FROM permissions WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .map_err(backend)?;
        let waits = p.state == PermissionState::Pending
            && !require_run(tx, &p.run_id)?.state.is_terminal()
            && hook_waits(&seen);
        if !waits {
            return Err(StoreError::Conflict(format!(
                "permission request #{id} does not wait for an answer any more"
            )));
        }
        let now = now_rfc3339();
        tx.execute(
            "UPDATE permissions SET state = ?2, reason = ?3, settled_at = ?4 WHERE id = ?1",
            params![id, state.as_str(), reason, now],
        )
        .map_err(backend)?;
        if state == PermissionState::AllowedRun {
            for twin in same_calls(tx, &p.run_id, &p.tool, &p.input, PermissionState::Pending)? {
                tx.execute(
                    "UPDATE permissions SET state = 'allowed', covered_by = ?2, settled_at = ?3 WHERE id = ?1",
                    params![twin, id, now],
                )
                .map_err(backend)?;
            }
        }
        append_event_tx(
            tx,
            &NewEvent {
                kind: PERMISSION_ANSWERED.into(),
                issue_id: Some(p.issue_id.clone()),
                run_id: Some(p.run_id.clone()),
                actor: Some(actor.to_string()),
                payload: serde_json::json!({ "id": id, "state": state.as_str() }),
            },
        )?;
        require_permission(tx, id)
    })
}

pub(crate) fn touch_permission(store: &SqliteStore, id: i64) -> Result<(), StoreError> {
    store.with_tx(|tx| {
        tx.execute(
            "UPDATE permissions SET seen_at = ?2 WHERE id = ?1",
            params![id, now_rfc3339()],
        )
        .map_err(backend)?;
        Ok(())
    })
}

pub(crate) fn close_permissions(
    store: &SqliteStore,
    run_id: &str,
    call: Option<(&str, &str)>,
) -> Result<(), StoreError> {
    store.with_tx(|tx| {
        let now = now_rfc3339();
        let Some((tool, input)) = call else {
            tx.execute(
                "UPDATE permissions SET state = 'unanswered', settled_at = ?2 WHERE state = 'pending' AND run_id = ?1",
                params![run_id, now],
            )
            .map_err(backend)?;
            return Ok(());
        };
        for id in same_calls(tx, run_id, tool, input, PermissionState::Pending)? {
            tx.execute(
                "UPDATE permissions SET state = 'unanswered', settled_at = ?2 WHERE id = ?1",
                params![id, now],
            )
            .map_err(backend)?;
        }
        Ok(())
    })
}

pub(crate) fn close_permission(store: &SqliteStore, id: i64) -> Result<(), StoreError> {
    store.with_tx(|tx| {
        tx.execute(
            "UPDATE permissions SET state = 'unanswered', settled_at = ?2 WHERE id = ?1 AND state = 'pending'",
            params![id, now_rfc3339()],
        )
        .map_err(backend)?;
        Ok(())
    })
}
