//! `klobuk issue …`

use std::path::Path;

use klobuk_core::*;
use serde::Serialize;

use crate::cli::{Cli, CommentArgs, CreateArgs, DepCmd, EditArgs, IssueCmd, ListArgs, ScopeCmd};
use crate::ctx::Ctx;
use crate::output::{AppError, Rendered};
use crate::worker;

pub fn run(cli: &Cli, cmd: &IssueCmd) -> Result<Rendered, AppError> {
    let ctx = Ctx::load(cli)?;
    let out = match cmd {
        IssueCmd::List(a) => list(&ctx, a),
        IssueCmd::Show { id, dossier } => show(&ctx, id, *dossier),
        IssueCmd::Create(a) => create(&ctx, a),
        IssueCmd::Edit(a) => edit(&ctx, a),
        IssueCmd::Ready => ready(&ctx),
        IssueCmd::Status { id, status } => set_status(&ctx, id, *status),
        IssueCmd::Dep { cmd } => dep(&ctx, cmd),
        IssueCmd::Claim { id, worker, note } => claim(&ctx, id, worker.as_deref(), note.clone()),
        IssueCmd::Release { id } => release(&ctx, id),
        IssueCmd::Finish { id, report } => finish(&ctx, id, report),
        IssueCmd::Comment(a) => comment(&ctx, a),
        IssueCmd::Inbox { peek, all } => inbox(&ctx, *peek, *all),
        IssueCmd::Handoff { id, to, body } => handoff(&ctx, id, to, body),
        IssueCmd::Scope { cmd } => scope(&ctx, cmd),
    }?;
    if !matches!(
        cmd,
        IssueCmd::List(_) | IssueCmd::Show { .. } | IssueCmd::Inbox { .. }
    ) {
        super::export::auto(&ctx)?;
    }
    Ok(out)
}

/// Reads `--body` or `--body-file` (UTF-8, BOM stripped, CRLF normalised).
pub fn read_body(inline: Option<&str>, file: Option<&Path>) -> Result<String, AppError> {
    match (inline, file) {
        (Some(b), _) => Ok(b.to_string()),
        (None, Some(p)) => {
            let raw = std::fs::read(p).map_err(|e| AppError::io(format!("{}: {e}", p.display())))?;
            let s = String::from_utf8(raw)
                .map_err(|_| AppError::validation(format!("{} is not valid UTF-8", p.display())))?;
            Ok(s.trim_start_matches('\u{feff}').replace("\r\n", "\n"))
        }
        (None, None) => Ok(String::new()),
    }
}

fn issue_line(i: &Issue) -> String {
    format!(
        "{:<10} {:<12} P{} {:<6} {}",
        i.id, i.status, i.priority, i.kind, i.title
    )
}

fn comment_line(c: &Comment) -> String {
    format!(
        "#{} {} **[{}] {}** -> to: {}\n    {}",
        c.id,
        c.issue_id,
        c.author,
        c.kind,
        c.to_lane,
        c.body.trim_end()
    )
}

fn require(ctx: &Ctx, id: &IssueId) -> Result<Issue, AppError> {
    ctx.store
        .get_issue(id)?
        .ok_or_else(|| AppError::not_found(format!("issue {id}")))
}

fn list(ctx: &Ctx, a: &ListArgs) -> Result<Rendered, AppError> {
    let filter = IssueFilter {
        status: if a.ready { Some(Status::Ready) } else { a.status },
        kind: a.kind,
        label: a.label.clone(),
        parent: None,
    };
    let issues = ctx.store.list_issues(&filter)?;
    let text = issues.iter().map(issue_line).collect::<Vec<_>>().join("\n");
    Rendered::new(&issues, text)
}

#[derive(Serialize)]
struct DepView {
    id: IssueId,
    title: String,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    handoffs: Option<Vec<Comment>>,
}

#[derive(Serialize)]
struct ShowView {
    issue: Issue,
    deps: Vec<DepView>,
    dependents: Vec<DepView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    claim: Option<Claim>,
    #[serde(skip_serializing_if = "Option::is_none")]
    comments: Option<Vec<Comment>>,
}

fn show(ctx: &Ctx, id: &IssueId, dossier: bool) -> Result<Rendered, AppError> {
    let issue = require(ctx, id)?;
    let deps = ctx.store.deps()?;
    let view_of = |other: &IssueId, with_handoffs: bool| -> Result<DepView, AppError> {
        let o = require(ctx, other)?;
        let handoffs = if with_handoffs {
            Some(
                ctx.store
                    .comments(other)?
                    .into_iter()
                    .filter(|c| {
                        c.kind == CommentType::Handoff && (c.to_lane == id.as_str() || c.to_lane == LANE_ALL)
                    })
                    .collect(),
            )
        } else {
            None
        };
        Ok(DepView {
            id: o.id,
            title: o.title,
            status: o.status,
            handoffs,
        })
    };
    let mut dep_views = Vec::new();
    for d in deps.iter().filter(|d| &d.issue_id == id) {
        dep_views.push(view_of(&d.depends_on, dossier)?);
    }
    let mut dependents = Vec::new();
    for d in deps.iter().filter(|d| &d.depends_on == id) {
        dependents.push(view_of(&d.issue_id, false)?);
    }
    let claim = ctx.store.active_claims()?.into_iter().find(|c| &c.issue_id == id);
    let comments = if dossier {
        Some(ctx.store.comments(id)?)
    } else {
        None
    };
    let view = ShowView {
        issue,
        deps: dep_views,
        dependents,
        claim,
        comments,
    };

    let mut text = format!(
        "{}\n{}\nstatus: {}  type: {}  priority: {}  estimate: {}\nscope: {}\n",
        view.issue.id,
        view.issue.title,
        view.issue.status,
        view.issue.kind,
        view.issue.priority,
        view.issue.estimate.as_deref().unwrap_or("-"),
        if view.issue.file_scope.is_empty() {
            "-".to_string()
        } else {
            view.issue.file_scope.join(" ")
        },
    );
    if !view.issue.body.is_empty() {
        text.push_str(&format!("\n{}\n", view.issue.body.trim_end()));
    }
    if !view.issue.acceptance.is_empty() {
        match review_label(&view.issue.acceptance) {
            Some(review) => text.push_str(&format!("\nacceptance ({review}):\n")),
            None => text.push_str("\nacceptance:\n"),
        }
        for (n, a) in (1..).zip(&view.issue.acceptance) {
            let verify = a.verify.as_ref().map(|v| format!(" [{v}]")).unwrap_or_default();
            text.push_str(&format!("  {} {n}. {}{verify}\n", a.mark(), a.text));
            if let Some(t) = &a.tick {
                text.push_str(&format!("      {}\n", t.check.how()));
            }
        }
    }
    if !view.deps.is_empty() {
        text.push_str("\ndepends on:\n");
        for d in &view.deps {
            text.push_str(&format!("  {} [{}] {}\n", d.id, d.status, d.title));
            for h in d.handoffs.iter().flatten() {
                text.push_str(&format!("    HANDOFF from {}: {}\n", h.author, h.body.trim_end()));
            }
        }
    }
    if let Some(c) = &view.claim {
        text.push_str(&format!("\nclaimed by {} at {}\n", c.worker, c.claimed_at));
    }
    if let Some(cs) = &view.comments {
        text.push_str(&format!("\ncomments ({}):\n", cs.len()));
        for c in cs {
            text.push_str(&format!("  {}\n", comment_line(c)));
        }
    }
    Rendered::new(&view, text.trim_end())
}

fn create(ctx: &Ctx, a: &CreateArgs) -> Result<Rendered, AppError> {
    if a.ready && !a.deps.is_empty() {
        return Err(AppError::validation(
            "--ready cannot be combined with --dep; use `klobuk issue ready` once deps are done",
        ));
    }
    let n = NewIssue {
        title: a.title.clone(),
        body: read_body(a.body.as_deref(), a.body_file.as_deref())?,
        kind: a.kind,
        status: if a.ready { Status::Ready } else { Status::Backlog },
        priority: a.priority,
        parent_id: a.parent.clone(),
        file_scope: a.file_scope.clone(),
        acceptance: a
            .acceptance
            .iter()
            .map(|t| Acceptance {
                text: t.clone(),
                verify: None,
                tick: None,
            })
            .collect(),
        estimate: a.estimate.clone(),
        labels: a.labels.clone(),
        source: a.source.clone(),
        deps: a.deps.clone(),
    };
    let issue = ctx.store.create_issue(&n)?;
    let text = issue.id.to_string();
    Rendered::new(&issue, text)
}

fn edit(ctx: &Ctx, a: &EditArgs) -> Result<Rendered, AppError> {
    let patch = IssuePatch {
        title: a.title.clone(),
        body: a.body.clone(),
        priority: a.priority,
        file_scope: (!a.file_scope.is_empty()).then(|| a.file_scope.clone()),
        acceptance: (!a.acceptance.is_empty()).then(|| {
            a.acceptance
                .iter()
                .map(|t| Acceptance {
                    text: t.clone(),
                    verify: None,
                    tick: None,
                })
                .collect()
        }),
        estimate: if a.clear_estimate {
            Some(None)
        } else {
            a.estimate.clone().map(Some)
        },
        labels: (!a.labels.is_empty()).then(|| a.labels.clone()),
        parent_id: if a.clear_parent {
            Some(None)
        } else {
            a.parent.clone().map(Some)
        },
    };
    let issue = ctx.store.update_issue(&a.id, &patch)?;
    let text = issue_line(&issue);
    Rendered::new(&issue, text)
}

fn ready(ctx: &Ctx) -> Result<Rendered, AppError> {
    let promoted = ctx.store.promote_ready()?;
    let text = if promoted.is_empty() {
        "nothing to promote".to_string()
    } else {
        format!(
            "promoted: {}",
            promoted
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    Rendered::new(&promoted, text)
}

fn set_status(ctx: &Ctx, id: &IssueId, status: Status) -> Result<Rendered, AppError> {
    let issue = ctx.store.set_status(id, status, &ctx.author())?;
    let text = issue_line(&issue);
    Rendered::new(&issue, text)
}

fn dep(ctx: &Ctx, cmd: &DepCmd) -> Result<Rendered, AppError> {
    match cmd {
        DepCmd::Add { id, on } => {
            let before = ctx.store.get_issue(id)?.map(|i| i.status);
            ctx.store.add_dep(id, on)?;
            let mut text = format!("{id} depends on {on}");
            // the store demotes a ready issue that now waits on open work; say so and why
            if before == Some(Status::Ready)
                && ctx.store.get_issue(id)?.map(|i| i.status) == Some(Status::Backlog)
            {
                let waits: Vec<String> = ctx
                    .store
                    .deps()?
                    .into_iter()
                    .filter(|d| &d.issue_id == id)
                    .filter(|d| {
                        ctx.store
                            .get_issue(&d.depends_on)
                            .ok()
                            .flatten()
                            .is_some_and(|i| i.status != Status::Done)
                    })
                    .map(|d| d.depends_on.to_string())
                    .collect();
                text.push_str(&format!("\n{id} -> backlog (waits for {})", waits.join(", ")));
            }
            Rendered::new(
                &Dep {
                    issue_id: id.clone(),
                    depends_on: on.clone(),
                },
                text,
            )
        }
        DepCmd::Rm { id, on } => {
            ctx.store.remove_dep(id, on)?;
            Rendered::new(
                &Dep {
                    issue_id: id.clone(),
                    depends_on: on.clone(),
                },
                format!("removed {id} -> {on}"),
            )
        }
    }
}

fn claim(ctx: &Ctx, id: &IssueId, worker: Option<&str>, note: Option<String>) -> Result<Rendered, AppError> {
    let worker = match worker {
        Some(w) => w.to_string(),
        None if ctx.lane == LANE_ORCHESTRATOR || ctx.lane == LANE_HUMAN => {
            return Err(AppError::validation(
                "no worker: pass --worker <name> or act as a lane (--lane <id>, KLOBUK_ISSUE, worktree cwd)",
            ))
        }
        None => ctx.lane.clone(),
    };
    let c = ctx.store.claim(
        id,
        &NewClaim {
            worker,
            run_id: None,
            worktree: Some(format!(
                "{}/{}",
                ctx.config.repo.worktrees_dir.trim_end_matches('/'),
                id
            )),
            branch: Some(format!("feat/{id}")),
            note,
        },
    )?;
    let text = format!(
        "{} claimed by {} ({})",
        c.issue_id,
        c.worker,
        c.branch.as_deref().unwrap_or("-")
    );
    Rendered::new(&c, text)
}

fn release(ctx: &Ctx, id: &IssueId) -> Result<Rendered, AppError> {
    ctx.store.release(id)?;
    let issue = require(ctx, id)?;
    let text = format!("{} released ({})", issue.id, issue.status);
    Rendered::new(&issue, text)
}

#[derive(Serialize)]
struct FinishView {
    issue: Issue,
    comment: Comment,
}

/// Ids of QUESTION comments to the human on this issue that nobody has answered yet. The store sets
/// `resolved_at` when an ANSWER replies to a question, but questions answered before that existed
/// keep it null, so the ANSWER's `reply_to` stays part of the test.
fn unanswered_questions(comments: &[Comment]) -> Vec<i64> {
    open_questions(comments).iter().map(|q| q.id).collect()
}

/// The QUESTION comments to the human among `comments` that nobody has answered, oldest first.
fn open_questions(comments: &[Comment]) -> Vec<&Comment> {
    comments
        .iter()
        .filter(|q| q.kind == CommentType::Question && q.to_lane == LANE_HUMAN && q.resolved_at.is_none())
        .filter(|q| {
            !comments
                .iter()
                .any(|a| a.kind == CommentType::Answer && a.reply_to == Some(q.id))
        })
        .collect()
}

/// The `author` value a comment posted from `lane` carries (same rule as `Ctx::author`).
fn lane_author(lane: &str) -> String {
    match lane {
        klobuk_core::LANE_ORCHESTRATOR | klobuk_core::LANE_HUMAN => lane.to_string(),
        l => format!("agent:{l}"),
    }
}

/// An ANSWER posted without `--reply-to` answers the open QUESTION that lane `to` asked on this
/// issue. `None` when `to` has no open question (the ANSWER stays a plain comment); an error when
/// it has several, so nothing is linked by accident.
fn answered_question(comments: &[Comment], to: &str) -> Result<Option<i64>, AppError> {
    let author = lane_author(to);
    let open: Vec<&Comment> = open_questions(comments)
        .into_iter()
        .filter(|q| q.author == author)
        .collect();
    match open.as_slice() {
        [] => Ok(None),
        [q] => Ok(Some(q.id)),
        many => {
            let list = many
                .iter()
                .map(|q| format!("#{} ({})", q.id, excerpt(&q.body)))
                .collect::<Vec<_>>()
                .join(", ");
            Err(AppError::usage(format!(
                "{to} has {} open QUESTIONs on this issue: {list}; pick one with --reply-to <id>",
                many.len()
            )))
        }
    }
}

/// First line of `body`, cut to 60 characters, for one-line listings.
fn excerpt(body: &str) -> String {
    let line = body.lines().next().unwrap_or("").trim();
    let mut out: String = line.chars().take(60).collect();
    if line.chars().count() > 60 {
        out.push_str("...");
    }
    out
}

fn finish(ctx: &Ctx, id: &IssueId, report: &Path) -> Result<Rendered, AppError> {
    if !report.is_file() {
        return Err(AppError::validation(format!(
            "report file {} does not exist",
            report.display()
        )));
    }
    let open = unanswered_questions(&ctx.store.comments(id)?);
    if !open.is_empty() {
        let ids = open
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(AppError::conflict(format!(
            "cannot finish {id}: a QUESTION to human is unanswered on the lane ({ids}); wait for the ANSWER (`klobuk issue inbox`) and finish again"
        )));
    }
    // the newest run whatever its state: a `failed` one is verified again after this finish.
    // Verification checks the rules again; refusing here spares it a round of gates. Without the run's
    // worktree (finished by hand, lane cleaned) there are no commits to read: a leftover directory with
    // no `.git` would make git answer for the repository around it
    if let Some(run) = ctx.store.runs(Some(id), false)?.last() {
        let wt = ctx.root.join(&run.worktree);
        if wt.join(".git").exists() {
            let breaches = worker::commit_breaches(ctx, &wt)?;
            if !breaches.is_empty() {
                return Err(AppError::conflict(format!(
                    "cannot finish {id}: commits of your branch break the [commits] rules:\n{}\n\n{}Then finish again.",
                    breaches.join("\n"),
                    worker::reword_step(&ctx.config.repo.default_branch)
                )));
            }
        }
    }
    let report_str = report.to_string_lossy().replace('\\', "/");
    let issue = ctx.store.set_status(id, Status::InReview, &ctx.author())?;
    let comment = ctx.store.add_comment(&NewComment {
        issue_id: id.clone(),
        author: ctx.author(),
        kind: CommentType::Status,
        to_lane: LANE_ALL.to_string(),
        body: format!("finished; report: {report_str}"),
        reply_to: None,
    })?;
    if let Some(run) = ctx.store.runs(Some(id), true)?.into_iter().last() {
        ctx.store.update_run(
            &run.id,
            &RunPatch {
                state: Some(RunState::Finishing),
                report_path: Some(report_str.clone()),
                ..RunPatch::default()
            },
        )?;
    }
    let text = format!("{} -> in-review; report {report_str}", issue.id);
    Rendered::new(&FinishView { issue, comment }, text)
}

fn comment(ctx: &Ctx, a: &CommentArgs) -> Result<Rendered, AppError> {
    let body = read_body(a.body.as_deref(), a.body_file.as_deref())?;
    post(ctx, &a.id, a.kind, &a.to, body, a.reply_to)
}

fn handoff(ctx: &Ctx, id: &IssueId, to: &str, body: &str) -> Result<Rendered, AppError> {
    post(ctx, id, CommentType::Handoff, to, body.to_string(), None)
}

fn post(
    ctx: &Ctx,
    id: &IssueId,
    kind: CommentType,
    to: &str,
    body: String,
    reply_to: Option<i64>,
) -> Result<Rendered, AppError> {
    let reply_to = match reply_to {
        None if kind == CommentType::Answer => answered_question(&ctx.store.comments(id)?, to.trim())?,
        r => r,
    };
    let c = ctx.store.add_comment(&NewComment {
        issue_id: id.clone(),
        author: ctx.author(),
        kind,
        to_lane: to.trim().to_string(),
        body,
        reply_to,
    })?;
    let mut text = format!(
        "#{} {} {} -> to: {} on {}",
        c.id, c.author, c.kind, c.to_lane, c.issue_id
    );
    if let (CommentType::Answer, Some(q)) = (c.kind, c.reply_to) {
        text.push_str(&format!(", answers #{q}"));
    }
    Rendered::new(&c, text)
}

fn inbox(ctx: &Ctx, peek: bool, all: bool) -> Result<Rendered, AppError> {
    let items = ctx.store.inbox(&ctx.lane, peek, all)?;
    let text = if items.is_empty() {
        "INBOX-EMPTY".to_string()
    } else {
        items.iter().map(comment_line).collect::<Vec<_>>().join("\n")
    };
    Rendered::new(&items, text)
}

#[derive(Serialize)]
struct ScopeView {
    id: IssueId,
    /// The scope after the change.
    file_scope: Vec<String>,
    /// Globs actually added or removed (duplicates and unknown globs are not listed).
    changed: Vec<String>,
    /// Ids of the `SCOPE:` QUESTIONs this call answered.
    answered: Vec<i64>,
}

/// First occurrence wins; the order the operator typed is kept.
fn unique(globs: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for g in globs {
        if !out.contains(g) {
            out.push(g.clone());
        }
    }
    out
}

/// Marker a worker puts at the start of a QUESTION to ask for a wider scope.
const SCOPE_REQUEST_PREFIX: &str = "SCOPE:";

/// `scope add|rm`. Orchestrator-only: `dispatch` refuses it inside a worker run because `Scope`
/// is not on `allowed_in_worker`'s list. Also the code behind a granted `SCOPE:` dialog (`Worker::keys`).
pub(crate) fn scope(ctx: &Ctx, cmd: &ScopeCmd) -> Result<Rendered, AppError> {
    let (id, globs, adding) = match cmd {
        ScopeCmd::Add { id, globs } => (id, unique(globs), true),
        ScopeCmd::Rm { id, globs } => (id, unique(globs), false),
    };
    let current = require(ctx, id)?.file_scope;
    let changed: Vec<String> = globs
        .iter()
        .filter(|g| current.contains(g) != adding)
        .cloned()
        .collect();
    let next: Vec<String> = if adding {
        current.iter().chain(changed.iter()).cloned().collect()
    } else {
        current.iter().filter(|g| !changed.contains(g)).cloned().collect()
    };
    // The store validates every glob (globset) before it writes, so an invalid one fails the
    // whole call with `validation` and the scope stays as it was. `rm` skips the check on
    // purpose: it only drops entries that are already stored.
    let issue = if changed.is_empty() {
        require(ctx, id)?
    } else {
        ctx.store.update_issue(
            id,
            &IssuePatch {
                file_scope: Some(next),
                ..IssuePatch::default()
            },
        )?
    };
    let answered = if adding {
        answer_scope_requests(ctx, id, &globs)?
    } else {
        Vec::new()
    };

    let mut text = format!(
        "{id} scope: {}",
        if issue.file_scope.is_empty() {
            "- (empty scope: no restriction)".to_string()
        } else {
            issue.file_scope.join(" ")
        }
    );
    if !answered.is_empty() {
        let ids = answered
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        text.push_str(&format!(
            "
answered scope request {ids}"
        ));
    }
    Rendered::new(
        &ScopeView {
            id: id.clone(),
            file_scope: issue.file_scope,
            changed,
            answered,
        },
        text,
    )
}

/// Posts an ANSWER (`reply_to` the question, so the `finish` guard lets go) for every open
/// `SCOPE:` QUESTION to the human on `id`. Safe to repeat: answered questions are skipped.
fn answer_scope_requests(ctx: &Ctx, id: &IssueId, globs: &[String]) -> Result<Vec<i64>, AppError> {
    let comments = ctx.store.comments(id)?;
    let open = unanswered_questions(&comments);
    let mut answered = Vec::new();
    for q in comments
        .iter()
        .filter(|c| open.contains(&c.id) && c.body.trim_start().starts_with(SCOPE_REQUEST_PREFIX))
    {
        ctx.store.add_comment(&NewComment {
            issue_id: id.clone(),
            author: ctx.author(),
            kind: CommentType::Answer,
            to_lane: id.to_string(),
            body: format!("scope extended: {}", globs.join(", ")),
            reply_to: Some(q.id),
        })?;
        answered.push(q.id);
    }
    Ok(answered)
}
