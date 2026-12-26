//! Ports: the interfaces adapters implement.

use std::io::{BufRead, Write};

use serde::{Deserialize, Serialize};

use crate::error::{ClaimError, StoreError};
use crate::ids::IssueId;
use crate::model::*;
use crate::run::{
    MergeItem, MergePatch, NewRun, NewValidation, Permission, PermissionAnswer, Run, RunPatch, Validation,
};
use crate::runtime::{AgentRuntime, RuntimeError};

/// How `import_jsonl` treats existing rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    /// Match on `uid`; the record with the newer `updated_at` wins. Deps and comments are idempotent.
    Upsert,
    /// Wipe issues, deps, comments and cursors first.
    Replace,
}

impl std::str::FromStr for ImportMode {
    type Err = crate::model::ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "upsert" => Ok(ImportMode::Upsert),
            "replace" => Ok(ImportMode::Replace),
            _ => Err(crate::model::ParseEnumError {
                kind: "import mode",
                value: s.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    pub issues_created: usize,
    pub issues_updated: usize,
    pub deps: usize,
    pub comments: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportOpts {
    pub include_comments: bool,
}

impl Default for ExportOpts {
    fn default() -> Self {
        ExportOpts {
            include_comments: true,
        }
    }
}

/// The issue store port.
///
/// Transactional guarantees every implementation must honour:
/// - `create_issue` allocates the next id, inserts the issue and its deps in **one** write
///   transaction; an unknown dep or a cycle leaves the store untouched.
/// - `claim` is atomic across processes: of N concurrent claims on one issue exactly one succeeds,
///   the others get `ClaimError::AlreadyClaimed`.
/// - Every mutation appends an `events` row in the same transaction.
pub trait IssueStore: Send + Sync {
    fn repo(&self) -> Result<RepoInfo, StoreError>;

    fn create_issue(&self, n: &NewIssue) -> Result<Issue, StoreError>;
    fn get_issue(&self, id: &IssueId) -> Result<Option<Issue>, StoreError>;
    /// Ordered by sequence number.
    fn list_issues(&self, f: &IssueFilter) -> Result<Vec<Issue>, StoreError>;
    fn update_issue(&self, id: &IssueId, p: &IssuePatch) -> Result<Issue, StoreError>;
    /// `Conflict` when the current status is terminal.
    fn set_status(&self, id: &IssueId, s: Status, actor: &str) -> Result<Issue, StoreError>;

    fn deps(&self) -> Result<Vec<Dep>, StoreError>;
    /// `Validation` on cycle or unknown issue.
    fn add_dep(&self, issue: &IssueId, on: &IssueId) -> Result<(), StoreError>;
    fn remove_dep(&self, issue: &IssueId, on: &IssueId) -> Result<(), StoreError>;
    /// Moves `backlog` issues whose deps are all `done` to `ready`; returns the promoted ids.
    fn promote_ready(&self) -> Result<Vec<IssueId>, StoreError>;
    /// Marks epics `done` once every child is terminal and at least one is `done`
    /// (see `scheduler::completable_epics`); returns the closed ids.
    fn close_completed_epics(&self) -> Result<Vec<IssueId>, StoreError>;

    fn claim(&self, id: &IssueId, c: &NewClaim) -> Result<Claim, ClaimError>;
    /// Deletes the claim; status `in-progress` goes back to `ready`.
    fn release(&self, id: &IssueId) -> Result<(), StoreError>;
    /// Links the active claim to a run (`NotFound` without a claim).
    fn set_claim_run(&self, id: &IssueId, run_id: &str) -> Result<(), StoreError>;
    fn active_claims(&self) -> Result<Vec<Claim>, StoreError>;

    fn add_comment(&self, c: &NewComment) -> Result<Comment, StoreError>;
    fn comments(&self, id: &IssueId) -> Result<Vec<Comment>, StoreError>;
    /// Unread comments relevant to `lane` (see crate docs for the relevance rule).
    /// `peek` leaves the read cursor untouched; `all` ignores relevance but still honours the cursor.
    fn inbox(&self, lane: &str, peek: bool, all: bool) -> Result<Vec<Comment>, StoreError>;
    /// Marks the unread comments of `issue` that are relevant to `lane` as read (advances that one
    /// cursor, nothing else) and returns how many there were.
    fn mark_read(&self, lane: &str, issue: &IssueId) -> Result<usize, StoreError>;

    fn append_event(&self, e: &NewEvent) -> Result<u64, StoreError>;
    fn events_since(&self, seq: u64, limit: usize) -> Result<Vec<Event>, StoreError>;
    /// Appends `e` only while its issue has exactly `before` events of its kind: check and write are
    /// one transaction, so of two callers that read the same history one gets `false`.
    fn append_nth_event(&self, e: &NewEvent, before: usize) -> Result<bool, StoreError>;
    /// The newest event of `kind` that belongs to run `run_id`, if there is one.
    fn last_run_event(&self, run_id: &str, kind: &str) -> Result<Option<Event>, StoreError>;

    fn export_jsonl(&self, w: &mut dyn Write, o: &ExportOpts) -> Result<(), StoreError>;
    fn import_jsonl(&self, r: &mut dyn BufRead, m: ImportMode) -> Result<ImportReport, StoreError>;

    // ---- runs (M2) ----
    /// Attempt = number of earlier runs for the issue + 1; state `starting`; id = ULID.
    fn create_run(&self, n: &NewRun) -> Result<Run, StoreError>;
    /// Emits `run.state` only when the state changes.
    fn update_run(&self, id: &str, p: &RunPatch) -> Result<Run, StoreError>;
    fn get_run(&self, id: &str) -> Result<Option<Run>, StoreError>;
    /// Ordered by start; `active_only` excludes terminal states.
    fn runs(&self, issue: Option<&IssueId>, active_only: bool) -> Result<Vec<Run>, StoreError>;

    // ---- merge queue (M2) ----
    /// `Conflict` while a non-terminal item for the issue exists.
    fn enqueue_merge(
        &self,
        issue: &IssueId,
        run_id: Option<&str>,
        branch: &str,
    ) -> Result<MergeItem, StoreError>;
    /// FIFO by id.
    fn merge_queue(&self) -> Result<Vec<MergeItem>, StoreError>;
    fn update_merge(&self, id: i64, p: &MergePatch) -> Result<MergeItem, StoreError>;

    // ---- permission requests ----
    /// Records a request of `run_id`, in **one** write transaction with the look for a grant: a request
    /// an earlier `ForRun` answer of the same run covers comes back `allowed` with `covered_by` set,
    /// any other one `pending`.
    fn request_permission(&self, run_id: &str, tool: &str, input: &str) -> Result<Permission, StoreError>;
    fn permission(&self, id: i64) -> Result<Option<Permission>, StoreError>;
    /// The requests that wait for the owner, oldest first: `pending`, of a run that has not ended, whose
    /// hook gave a sign within [`crate::run::PERMISSION_STALE_S`].
    fn pending_permissions(&self) -> Result<Vec<Permission>, StoreError>;
    /// `Conflict` when the request does not wait any more; `Validation` for a denial without a reason.
    /// `ForRun` also allows the other pending requests of the run with the same tool and input
    /// ([`crate::run::permission_key`]).
    fn answer_permission(&self, id: i64, a: &PermissionAnswer, actor: &str)
        -> Result<Permission, StoreError>;
    /// The hook of a pending request is still waiting.
    fn touch_permission(&self, id: i64) -> Result<(), StoreError>;
    /// Marks the pending requests of `run_id` `unanswered`; with `call`, only those of that tool and input.
    fn close_permissions(&self, run_id: &str, call: Option<(&str, &str)>) -> Result<(), StoreError>;
    /// Marks one request `unanswered` if it is still pending.
    fn close_permission(&self, id: i64) -> Result<(), StoreError>;

    // ---- validation history ----
    /// Appends one finished validation run; `finished_at` is now. Nothing is ever pruned.
    fn record_validation(&self, v: &NewValidation) -> Result<Validation, StoreError>;
    /// Newest first; of one issue, or of all.
    fn validations(&self, issue: Option<&IssueId>) -> Result<Vec<Validation>, StoreError>;
}

/// A runtime that can also run the loop of `klobuk serve` in a terminal of its own, outside the process
/// that asks for it (`AgentRuntime::open_workspace` makes the terminal).
pub trait LoopHost: AgentRuntime {
    /// Types `program args…` into the shell of the pane and submits it. `args` are typed as they are;
    /// only `program`, a path, is quoted for the shell.
    fn run_in_pane(&self, pane_id: &str, program: &str, args: &[&str]) -> Result<(), RuntimeError>;
    /// Brings the workspace to the front.
    fn focus_workspace(&self, workspace_id: &str) -> Result<(), RuntimeError>;
}
