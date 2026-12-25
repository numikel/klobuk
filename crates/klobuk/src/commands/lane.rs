//! `klobuk lane list|check|clean` — claims joined with worktree existence; removal of finished lanes.

use std::path::{Path, PathBuf};

use klobuk_core::config::CleanKind;
use klobuk_core::{Claim, IssueId, IssueStore, Vcs, VcsError};
use klobuk_vcs::GitCli;
use serde::{Deserialize, Serialize};

use super::merge::close_merged_terminals;
use crate::cli::{Cli, LaneCmd};
use crate::ctx::{write_json, Ctx, FACTORY_DIR};
use crate::output::{AppError, ErrorCode, Rendered};
use crate::telemetry;
use crate::worker::RUNS_DIR;

#[derive(Serialize)]
struct LaneView {
    #[serde(flatten)]
    claim: Claim,
    worktree_exists: bool,
}

fn lanes(ctx: &Ctx) -> Result<Vec<LaneView>, AppError> {
    let wt_dir = ctx.config.repo.worktrees_dir.clone();
    Ok(ctx
        .store
        .active_claims()?
        .into_iter()
        .map(|claim| {
            let rel = claim
                .worktree
                .clone()
                .unwrap_or_else(|| format!("{wt_dir}/{}", claim.issue_id));
            let worktree_exists = ctx.root.join(rel).is_dir();
            LaneView {
                claim,
                worktree_exists,
            }
        })
        .collect())
}

fn vcs_err(e: VcsError) -> AppError {
    match e {
        VcsError::NotFound(m) => AppError::not_found(m),
        VcsError::Dirty(_) | VcsError::Unmerged(_) => AppError::conflict(e.to_string()),
        VcsError::Git(m) => AppError::new(ErrorCode::Backend, m),
        VcsError::Io(m) => AppError::io(m),
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct Cleaned {
    pub id: IssueId,
    pub worktree: String,
    pub removed: bool,
}

/// A lane `lane clean --all` left alone, and why.
#[derive(Serialize, Clone, Debug)]
pub struct Refused {
    pub id: IssueId,
    pub worktree: String,
    pub reason: String,
}

/// `<worktrees_dir>/<id>`, relative to the repo root.
pub(crate) fn lane_rel(ctx: &Ctx, id: &IssueId) -> String {
    format!("{}/{id}", ctx.config.repo.worktrees_dir.trim_end_matches('/'))
}

/// Minutes waited before each further try of a removal that could not finish; after the last one
/// the directory is left for the owner.
const RETRY_AFTER_MIN: [i64; 6] = [1, 2, 5, 15, 30, 60];

/// A removal after a merge that has passed its checks and is not finished yet. It is written before
/// git starts, so a process that dies inside the removal leaves it for the next one. The list is in
/// `.factory/runs/removals.json`: tries are kept there and not as events, which would fill the log.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) struct Removal {
    /// Whose directory: `<worktrees_dir>/<id>`.
    pub id: IssueId,
    /// The merged issue the removal belongs to.
    pub issue: IssueId,
    pub kind: CleanKind,
    /// When the directory was created, so another one under the same name is not taken for it.
    #[serde(default)]
    pub created: Option<u64>,
    /// Tries that have failed.
    #[serde(default)]
    pub tries: u32,
    /// Unix seconds before which it is not tried again.
    #[serde(default)]
    pub next_at: i64,
    /// Why the last try failed.
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub gave_up: bool,
}

fn removals_path(ctx: &Ctx) -> PathBuf {
    ctx.root.join(FACTORY_DIR).join(RUNS_DIR).join("removals.json")
}

/// The unfinished removals. A file that cannot be read counts as none: nothing is then deleted.
pub(crate) fn removals(ctx: &Ctx) -> Vec<Removal> {
    std::fs::read_to_string(removals_path(ctx))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub(crate) fn removal_of(ctx: &Ctx, id: &IssueId) -> Option<Removal> {
    removals(ctx).into_iter().find(|r| &r.id == id)
}

/// Replaces the record of `id` with `record`; `None` drops it. A list that cannot be written costs
/// the retry only (`repo doctor` still names the directory), so it is a warning.
fn keep_removal(ctx: &Ctx, id: &IssueId, record: Option<Removal>) {
    let mut list = removals(ctx);
    let before = list.len();
    list.retain(|r| &r.id != id);
    if record.is_none() && list.len() == before {
        return;
    }
    list.extend(record);
    if let Err(e) = write_json(&removals_path(ctx), &list) {
        telemetry::warn(&format!("klobuk: cannot record the removal of a worktree: {e}"));
    }
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

fn created(dir: &Path) -> Option<u64> {
    let at = std::fs::metadata(dir).ok()?.created().ok()?;
    let since = at.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_nanos()).ok()
}

/// Counts a failed try and says when the next one is due; `true` when that was the last one.
fn count_try(record: &mut Removal, reason: String) -> bool {
    record.reason = reason;
    let wait = RETRY_AFTER_MIN.get(record.tries as usize);
    record.tries += 1;
    record.gave_up = wait.is_none();
    record.next_at = now() + wait.map_or(0, |m| m * 60);
    record.gave_up
}

/// Deletes what is left of a directory git has dropped, if it is still the one the record is about.
fn finish_leftover(ctx: &Ctx, record: &Removal) -> Result<(), AppError> {
    let wt = ctx.root.join(lane_rel(ctx, &record.id));
    if record.created.is_some() && record.created != created(&wt) {
        keep_removal(ctx, &record.id, None);
        return Err(AppError::conflict(
            "another directory is there now than the one klobuk was removing; left alone",
        ));
    }
    let worktrees = wt.parent().unwrap_or(&ctx.root);
    GitCli.remove_leftover(worktrees, &wt).map_err(vcs_err)?;
    keep_removal(ctx, &record.id, None);
    Ok(())
}

/// What a due try of an unfinished removal came to. A try that failed with more to come is not
/// among them: it is silent.
pub(crate) enum Retried {
    Removed,
    /// Final: the checks refuse the lane now, or the directory is another one.
    Refused(String),
    /// The tries are used up; the record stays for `repo doctor` and `lane clean`. With
    /// `terminal_open`, a terminal of the task could not be closed before the last try.
    GaveUp {
        why: String,
        terminal_open: bool,
    },
}

/// One try for every unfinished removal that is due. A claimed lane or one with an active run waits.
pub(crate) fn retry_removals(ctx: &Ctx) -> Result<Vec<(Removal, Retried)>, AppError> {
    let mut done = Vec::new();
    for mut record in removals(ctx) {
        let id = record.id.clone();
        let wt = ctx.root.join(lane_rel(ctx, &id));
        if !wt.is_dir() {
            keep_removal(ctx, &id, None);
            done.push((record, Retried::Removed));
            continue;
        }
        if record.gave_up || record.next_at > now() {
            continue;
        }
        if ctx.store.active_claims()?.iter().any(|c| c.issue_id == id)
            || !ctx.store.runs(Some(&id), true)?.is_empty()
        {
            record.next_at = now() + RETRY_AFTER_MIN[0] * 60;
            keep_removal(ctx, &id, Some(record));
            continue;
        }
        let terminal_open = close_merged_terminals(ctx, &record.issue);
        // still listed: the process died or the removal did not start, so every check is made again
        let outcome = match GitCli.worktree_listed(&ctx.root, &wt) {
            Ok(true) => clean_lane(ctx, &id, false, Some((&record.issue, record.kind))).map(drop),
            Ok(false) => finish_leftover(ctx, &record),
            Err(e) => Err(vcs_err(e)),
        };
        match outcome {
            Ok(()) => done.push((record, Retried::Removed)),
            // a check says no (dirty, unmerged, ...): final, nothing is forced
            Err(e) if matches!(e.code, ErrorCode::Conflict) => {
                keep_removal(ctx, &id, None);
                done.push((record, Retried::Refused(e.message)));
            }
            Err(e) => match removal_of(ctx, &id) {
                None => done.push((record, Retried::Refused(e.message))),
                Some(mut kept) => {
                    // `clean_lane` has counted its own try already
                    let counted = kept.tries > record.tries;
                    if !counted {
                        count_try(&mut kept, e.message);
                        keep_removal(ctx, &id, Some(kept.clone()));
                    }
                    if kept.gave_up {
                        let why = kept.reason.clone();
                        done.push((kept, Retried::GaveUp { why, terminal_open }));
                    }
                }
            },
        }
    }
    Ok(done)
}

/// Removes `<worktrees_dir>/<id>` without force and keeps the branch. Refuses a claimed lane, a dirty
/// worktree, a lane without a commit of its own (`worktree_remove` would take it through the ancestor
/// path) and a branch that is not merged (`worktree_remove`). `dry_run` runs every check except that last
/// one, which only `worktree_remove` can answer, and removes nothing.
///
/// `after_merge` (the merged issue and what kind of clean-up this is) records the removal once the
/// checks pass, so that one that cannot finish is tried again. A directory git has dropped already is
/// finished from that record, and only from it.
pub(crate) fn clean_lane(
    ctx: &Ctx,
    id: &IssueId,
    dry_run: bool,
    after_merge: Option<(&IssueId, CleanKind)>,
) -> Result<Cleaned, AppError> {
    if ctx.store.active_claims()?.iter().any(|c| &c.issue_id == id) {
        return Err(AppError::conflict(format!(
            "{id} is claimed; release or finish it before cleaning its lane"
        )));
    }
    let rel = lane_rel(ctx, id);
    let wt = ctx.root.join(&rel);
    if !wt.is_dir() {
        return Err(AppError::not_found(format!("no worktree {rel} for {id}")));
    }
    let vcs = GitCli;
    let done = |removed| Cleaned {
        id: id.clone(),
        worktree: rel.clone(),
        removed,
    };
    let pending = removal_of(ctx, id);
    // asked before any check: inside a folder without its `.git`, git answers for the repository
    // around it, so no check would be about the folder
    if !vcs.worktree_listed(&ctx.root, &wt).map_err(vcs_err)? {
        let Some(record) = &pending else {
            return Err(AppError::conflict(format!(
                "{rel} is not a git worktree; left alone (look inside, then delete the folder and run \
                 `git worktree prune`)"
            )));
        };
        if !dry_run {
            finish_leftover(ctx, record)?;
        }
        return Ok(done(!dry_run));
    }
    let dirty = vcs.status_porcelain(&wt).map_err(vcs_err)?;
    if !dirty.is_empty() {
        return Err(vcs_err(VcsError::Dirty(dirty)));
    }
    // A lane whose HEAD is still the base of its latest run has no work of its own: not "finished".
    if let Some(run) = ctx.store.runs(Some(id), false)?.last() {
        if vcs.head(&wt).map_err(vcs_err)? == run.base_sha {
            return Err(AppError::conflict(format!(
                "{id} has no commits of its own (HEAD is still the run's base {}); nothing to clean",
                run.base_sha
            )));
        }
    }
    if dry_run {
        return Ok(done(false));
    }
    let record = match after_merge {
        Some((issue, kind)) => {
            vcs.worktree_check(&ctx.root, &wt).map_err(vcs_err)?;
            let record = Removal {
                id: id.clone(),
                issue: issue.clone(),
                kind,
                created: created(&wt),
                tries: pending.as_ref().map_or(0, |r| r.tries),
                // due again only if this process dies before it has said how it went
                next_at: now() + RETRY_AFTER_MIN[0] * 60,
                reason: String::new(),
                gave_up: false,
            };
            keep_removal(ctx, id, Some(record.clone()));
            Some(record)
        }
        None => None,
    };
    if let Err(e) = vcs.worktree_remove(&ctx.root, &wt) {
        if let Some(mut record) = record {
            // worth another try: git has dropped it and could not delete it all, or a directory
            // could not be read. Anything else is a refusal, as ever.
            let dropped = wt.is_dir() && matches!(vcs.worktree_listed(&ctx.root, &wt), Ok(false));
            let again = dropped || matches!(e, VcsError::Io(_));
            if again {
                count_try(&mut record, e.to_string());
            }
            keep_removal(ctx, id, again.then_some(record));
        }
        return Err(vcs_err(e));
    }
    keep_removal(ctx, id, None);
    Ok(done(true))
}

/// `clean_lane` for the callers that sweep lanes nobody asked about by name (`--all`, the merge queue):
/// a lane whose run is still active is theirs and stays, even if its claim was dropped.
pub(crate) fn clean_finished_lane(
    ctx: &Ctx,
    id: &IssueId,
    dry_run: bool,
    after_merge: Option<(&IssueId, CleanKind)>,
) -> Result<Cleaned, AppError> {
    if !ctx.store.runs(Some(id), true)?.is_empty() {
        return Err(AppError::conflict(format!(
            "{id} has a run that is still active; abort or finish it first"
        )));
    }
    let done = clean_lane(ctx, id, dry_run, after_merge)?;
    // a directory git has dropped already has no branch to ask about
    if dry_run && removal_of(ctx, id).is_none() {
        // only `worktree_remove` answers "merged?" in a real run; a dry run asks git the same question
        let wt = ctx.root.join(&done.worktree);
        let branch = GitCli.current_branch(&wt).map_err(vcs_err)?;
        if !merged_into_head(&ctx.root, &branch) {
            return Err(vcs_err(VcsError::Unmerged(branch)));
        }
    }
    Ok(done)
}

/// Whether `branch` is in `HEAD` of `root`, as `GitCli::worktree_remove` judges it: an ancestor, or every
/// commit has a patch-equivalent in `HEAD` (a rebase-merge rewrote the SHAs) and at least one is ahead.
/// A git failure counts as "not merged", the safe answer for a preview.
fn merged_into_head(root: &std::path::Path, branch: &str) -> bool {
    let git = |args: &[&str]| {
        klobuk_core::otel::withhold_keys(&mut std::process::Command::new("git"))
            .args(args)
            .current_dir(root)
            .stdin(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    if git(&["merge-base", "--is-ancestor", branch, "HEAD"]).is_some() {
        return true;
    }
    let range = format!("HEAD..{branch}");
    match (
        git(&["cherry", "HEAD", branch]),
        git(&["rev-list", "--count", &range]),
    ) {
        (Some(cherry), Some(ahead)) => {
            !cherry.lines().any(|l| l.starts_with('+')) && ahead.trim().parse::<u64>().is_ok_and(|n| n > 0)
        }
        _ => false,
    }
}

fn clean(ctx: &Ctx, id: &IssueId, dry_run: bool) -> Result<Rendered, AppError> {
    let done = clean_lane(ctx, id, dry_run, None)?;
    let text = if done.removed {
        format!("removed worktree {} (branch kept)", done.worktree)
    } else {
        format!("dry-run: would remove worktree {} (branch kept)", done.worktree)
    };
    Rendered::new(&done, text)
}

#[derive(Serialize)]
struct Swept {
    dry_run: bool,
    cleaned: Vec<Cleaned>,
    refused: Vec<Refused>,
}

/// `lane clean` for every directory under the worktrees directory, by name. A refusal (claimed, dirty,
/// unmerged, ...) is an entry of `refused`, never an error, so one stuck lane does not hide the rest.
fn clean_all(ctx: &Ctx, dry_run: bool) -> Result<Rendered, AppError> {
    let dir = ctx.root.join(&ctx.config.repo.worktrees_dir);
    let mut ids: Vec<IssueId> = match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .filter(|e| e.path().is_dir())
            .filter_map(|e| e.file_name().to_str()?.parse().ok())
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(AppError::io(format!("{}: {e}", dir.display()))),
    };
    ids.sort_by_key(ToString::to_string);
    let (mut cleaned, mut refused) = (Vec::new(), Vec::new());
    for id in ids {
        match clean_finished_lane(ctx, &id, dry_run, None) {
            Ok(done) => cleaned.push(done),
            Err(e) => refused.push(Refused {
                worktree: lane_rel(ctx, &id),
                id,
                reason: e.message,
            }),
        }
    }
    let verb = if dry_run {
        "dry-run: would remove"
    } else {
        "removed"
    };
    let mut lines: Vec<String> = cleaned
        .iter()
        .map(|c| format!("{verb} worktree {} (branch kept)", c.worktree))
        .collect();
    lines.extend(
        refused
            .iter()
            .map(|r| format!("kept {}: {}", r.worktree, r.reason)),
    );
    if lines.is_empty() {
        lines.push("no worktrees to clean".into());
    }
    Rendered::new(
        &Swept {
            dry_run,
            cleaned,
            refused,
        },
        lines.join(
            "
",
        ),
    )
}

pub fn run(cli: &Cli, cmd: &LaneCmd) -> Result<Rendered, AppError> {
    let ctx = Ctx::load(cli)?;
    match cmd {
        LaneCmd::Clean {
            all: true, dry_run, ..
        } => clean_all(&ctx, *dry_run),
        LaneCmd::Clean {
            id: Some(id),
            dry_run,
            ..
        } => clean(&ctx, id, *dry_run),
        // clap guarantees an id unless `--all`
        LaneCmd::Clean { id: None, .. } => Err(AppError::usage("`klobuk lane clean` needs an id or --all")),
        LaneCmd::List => {
            let v = lanes(&ctx)?;
            let text = if v.is_empty() {
                "no active lanes".to_string()
            } else {
                v.iter()
                    .map(|l| {
                        format!(
                            "{:<10} {:<14} {:<22} {}",
                            l.claim.issue_id,
                            l.claim.worker,
                            l.claim.worktree.as_deref().unwrap_or("-"),
                            if l.worktree_exists { "ok" } else { "MISSING" }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Rendered::new(&v, text)
        }
        LaneCmd::Check => {
            #[derive(Serialize)]
            struct Check {
                stale: Vec<IssueId>,
                ok: bool,
            }
            let stale: Vec<IssueId> = lanes(&ctx)?
                .into_iter()
                .filter(|l| !l.worktree_exists)
                .map(|l| l.claim.issue_id)
                .collect();
            let text = if stale.is_empty() {
                "OK: every claim has a worktree".to_string()
            } else {
                format!(
                    "STALE (claim without worktree): {}",
                    stale
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            };
            Rendered::new(
                &Check {
                    ok: stale.is_empty(),
                    stale,
                },
                text,
            )
        }
    }
}
