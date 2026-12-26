//! clap definitions. Every subcommand honours the global `--json`, `--repo`, `--lane`, `-q`.
//!
//! `IssueId`, `Status`, `IssueType` and `CommentType` parse through their `FromStr`, so a bad value
//! is a clap usage error (exit 2) before any store access.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use klobuk_core::{CommentType, ImportMode, IssueId, IssueType, PlanFormat, Status};

use crate::telemetry::LogFormat;

#[derive(Parser, Debug)]
#[command(
    name = "klobuk",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("KLOBUK_GIT_SHA"), ")"),
    about = "Klobuk, the autonomous software factory: local issue store and worker dispatcher"
)]
#[command(propagate_version = true)]
pub struct Cli {
    /// Repository root or any path inside it (default: current directory).
    #[arg(long, global = true, value_name = "PATH")]
    pub repo: Option<PathBuf>,
    /// Act as this lane (issue id, `orchestrator` or `human`). Default: env KLOBUK_ISSUE, then worktree cwd.
    /// Refused (exit 2) inside a worker (KLOBUK_ISSUE / KLOBUK_RUN set) unless it names the worker's own issue.
    #[arg(long, global = true, value_name = "LANE")]
    pub lane: Option<String>,
    /// Machine-readable output: `{"ok":true,"result":…}` or `{"ok":false,"error":{…}}`.
    #[arg(long, global = true)]
    pub json: bool,
    /// Suppress human output (JSON output is unaffected).
    #[arg(short = 'q', long, global = true)]
    pub quiet: bool,
    #[command(subcommand)]
    pub cmd: Cmd,
}

// Parsed once per process; the size difference between variants is irrelevant here.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Repository registration and health.
    Repo {
        #[command(subcommand)]
        cmd: RepoCmd,
    },
    /// Issues, dependencies, claims and comments.
    Issue {
        #[command(subcommand)]
        cmd: IssueCmd,
    },
    /// Plans: import a markdown task list as issues.
    Plan {
        #[command(subcommand)]
        cmd: PlanCmd,
    },
    /// GitHub integration: mirror issues (`gh sync`).
    Gh {
        #[command(subcommand)]
        cmd: GhCmd,
    },
    /// Planning methodologies: shipped manifests and `.factory/methodologies/`.
    Method {
        #[command(subcommand)]
        cmd: MethodCmd,
    },
    /// Lanes = active claims and their worktrees.
    Lane {
        #[command(subcommand)]
        cmd: LaneCmd,
    },
    /// Worker runs (M1: allocation plan only).
    Run {
        #[command(subcommand)]
        cmd: RunCmd,
    },
    /// Local merge queue: rebase, gates, fast-forward.
    Merge {
        #[command(subcommand)]
        cmd: MergeCmd,
    },
    /// Claude Code hooks (run inside a worker session; JSON on stdin).
    Hook {
        #[command(subcommand)]
        cmd: HookCmd,
    },
    /// Terminal UI (run it as a pane in Herdr).
    Tui(TuiArgs),
    /// Orchestrator loop: promote ready issues, watch runs, process the merge queue.
    Serve(ServeArgs),
    /// Write `.factory/issues.jsonl` (or `--out`).
    Export(ExportArgs),
    /// Load a JSONL export into this store.
    Import(ImportArgs),
    /// Show or change the editable keys of `.factory/config.toml`.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// What the runs cost: totals per epic, averages per task run and per review run (read-only).
    Cost(CostArgs),
}

#[derive(Args, Debug)]
pub struct CostArgs {
    /// List the tasks of this epic with their own cost and the cost of their reviews.
    #[arg(long, value_name = "ID")]
    pub epic: Option<IssueId>,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Current values of the editable keys.
    Show,
    /// Change one editable key, keeping comments and layout. No key needs a restart: a running
    /// `klobuk serve` takes it on its next tick, `worker.questions` and `worker.question_wait_minutes`
    /// apply at the next question, and `planner.*` is read by the next `klobuk plan` only. An
    /// `--interval` or `--max-ticks` flag of `serve` still wins over its key.
    Set {
        /// Dotted key, e.g. `scheduler.max_parallel` (see `klobuk config show`).
        key: String,
        /// TOML scalar or array (`true`, `5`, `2.5`, `["a"]`, `"quoted"`); anything else is a plain string.
        value: String,
    },
}

#[derive(Args, Debug)]
pub struct TuiArgs {
    /// Render one frame as plain text and exit (no raw mode).
    #[arg(long)]
    pub once: bool,
    /// Initial view: board | agents | inbox | queue | log.
    #[arg(long)]
    pub view: Option<String>,
    /// Make sure the loop runs: start `klobuk serve --dispatch` in its own Herdr workspace, or attach to
    /// the loop that already runs. Closing the TUI stops nothing.
    #[arg(long)]
    pub serve: bool,
}

#[derive(Args, Debug)]
pub struct ServeArgs {
    /// How the loop prints: `text`, each line starting with the time, or `json`, one object per line
    /// on stdout for every message of the loop and every new event of the store. `json` cannot be
    /// combined with `--json`.
    #[arg(long, value_enum, default_value_t = LogFormat::Text)]
    pub log_format: LogFormat,
    /// Seconds between ticks (>= 1); default `[serve] interval_s` (10).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub interval: Option<u64>,
    /// Run a single tick and exit.
    #[arg(long)]
    pub once: bool,
    /// Also start workers for the ready issues the allocation plan selects (autonomous mode).
    #[arg(long)]
    pub dispatch: bool,
    /// Keep ticking until nothing is left to do, then print a summary and exit
    /// (reasons: all_done, max_ticks, stuck; stuck exits 3). While the only obstacle is something that
    /// waits for you (a question, a blocked or failed run, issue or merge), the loop keeps waiting.
    #[arg(long, conflicts_with = "once")]
    pub until_done: bool,
    /// With --until-done: stop after this many ticks (>= 1); default `[serve] max_ticks` (none).
    #[arg(long, requires = "until_done", value_parser = clap::value_parser!(u64).range(1..))]
    pub max_ticks: Option<u64>,
    /// With --until-done: do not wait for you; end with `stuck` (exit 3) as soon as nothing runs or can
    /// start, even when something waits for your answer (the behaviour before the loop learned to wait).
    #[arg(long, requires = "until_done", conflicts_with = "once")]
    pub exit_when_waiting: bool,
    /// Ask the running loop to stop and return at once. It finishes the step it is in (a gate run is
    /// never cut off), records the reason and exits.
    #[arg(long, conflicts_with_all = ["interval", "once", "dispatch", "until_done", "log_format"])]
    pub stop: bool,
    /// With --stop: why the loop stops, as the TUI and `repo doctor` show it.
    #[arg(long, requires = "stop", value_name = "TEXT")]
    pub reason: Option<String>,
}

#[derive(Args, Debug)]
pub struct ExportArgs {
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Exit 1 when the export holds an e-mail address or a secret-like string (the file is still written).
    #[arg(long)]
    pub strict: bool,
}

#[derive(Args, Debug)]
pub struct ImportArgs {
    pub file: PathBuf,
    /// `upsert` (match on uid, newer wins) or `replace` (wipe first).
    #[arg(long, default_value = "upsert")]
    pub mode: ImportMode,
}

#[derive(Subcommand, Debug)]
pub enum RepoCmd {
    /// Create `.factory/` (config + database) and register the repository.
    Init(InitArgs),
    /// Counts per status, active claims, next id.
    Status,
    /// Check git, config, database and optional tools (herdr, claude).
    Doctor,
}

#[derive(Args, Debug)]
pub struct InitArgs {
    /// Issue id prefix (`^[a-z][a-z0-9]{0,15}$`), default `kb`.
    #[arg(long)]
    pub prefix: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum IssueCmd {
    /// List issues (ordered by id).
    List(ListArgs),
    /// Show one issue with its dependencies; `--dossier` adds comments and dependency hand-offs.
    Show {
        id: IssueId,
        #[arg(long)]
        dossier: bool,
    },
    /// Create an issue (backlog unless `--ready`).
    Create(CreateArgs),
    /// Patch fields of an issue; omitted flags are left untouched.
    Edit(EditArgs),
    /// Promote backlog issues whose dependencies are all done to `ready`.
    Ready,
    /// Set the status directly (`backlog|ready|in-progress|blocked|in-review|done|cancelled`).
    Status { id: IssueId, status: Status },
    /// Dependency edges.
    Dep {
        #[command(subcommand)]
        cmd: DepCmd,
    },
    /// Claim a ready issue for a worker (default worker = current lane). Exit 3 if already claimed.
    Claim {
        id: IssueId,
        #[arg(long)]
        worker: Option<String>,
        #[arg(long)]
        note: Option<String>,
    },
    /// Drop the claim; `in-progress` goes back to `ready`.
    Release { id: IssueId },
    /// Worker ritual: mark `in-review` and post a STATUS comment pointing at the report file.
    Finish {
        id: IssueId,
        #[arg(long)]
        report: PathBuf,
    },
    /// Post a typed comment on an issue.
    Comment(CommentArgs),
    /// Unread comments relevant to the current lane (advances the read cursor unless `--peek`).
    Inbox {
        #[arg(long)]
        peek: bool,
        /// Ignore relevance; show every unread comment.
        #[arg(long)]
        all: bool,
    },
    /// Shorthand for `comment --type HANDOFF`.
    Handoff {
        id: IssueId,
        #[arg(long)]
        to: String,
        #[arg(long)]
        body: String,
    },
    /// Extend or shrink an issue's file scope (orchestrator only; refused inside a worker run).
    Scope {
        #[command(subcommand)]
        cmd: ScopeCmd,
    },
}

#[derive(Subcommand, Debug)]
pub enum ScopeCmd {
    /// Add globs to the file scope (duplicates ignored). Also answers an open `SCOPE:` QUESTION to `human`.
    Add {
        id: IssueId,
        #[arg(required = true, num_args = 1..)]
        globs: Vec<String>,
    },
    /// Remove globs from the file scope (globs that are not in it are ignored).
    Rm {
        id: IssueId,
        #[arg(required = true, num_args = 1..)]
        globs: Vec<String>,
    },
}

#[derive(Args, Debug, Default)]
pub struct ListArgs {
    #[arg(long)]
    pub status: Option<Status>,
    #[arg(long = "type")]
    pub kind: Option<IssueType>,
    #[arg(long)]
    pub label: Option<String>,
    /// Only `ready` issues (shorthand for `--status ready`).
    #[arg(long, conflicts_with = "status")]
    pub ready: bool,
}

#[derive(Args, Debug)]
pub struct CreateArgs {
    #[arg(long)]
    pub title: String,
    #[arg(long, conflicts_with = "body_file")]
    pub body: Option<String>,
    /// Read the body from a UTF-8 file.
    #[arg(long)]
    pub body_file: Option<PathBuf>,
    #[arg(long = "type", default_value = "task")]
    pub kind: IssueType,
    #[arg(long, default_value_t = 2)]
    pub priority: i64,
    #[arg(long)]
    pub parent: Option<IssueId>,
    /// File scope glob (repeatable).
    #[arg(long = "scope")]
    pub file_scope: Vec<String>,
    /// Acceptance criterion (repeatable).
    #[arg(long = "accept")]
    pub acceptance: Vec<String>,
    #[arg(long)]
    pub estimate: Option<String>,
    #[arg(long = "label")]
    pub labels: Vec<String>,
    /// Dependency (repeatable).
    #[arg(long = "dep")]
    pub deps: Vec<IssueId>,
    /// Start as `ready` (only allowed without `--dep`).
    #[arg(long)]
    pub ready: bool,
    /// Origin marker, e.g. `specs/001/tasks.md#T003`.
    #[arg(long)]
    pub source: Option<String>,
}

#[derive(Args, Debug)]
pub struct EditArgs {
    pub id: IssueId,
    #[arg(long)]
    pub title: Option<String>,
    #[arg(long)]
    pub body: Option<String>,
    #[arg(long)]
    pub priority: Option<i64>,
    /// Replace the whole file scope (repeatable).
    #[arg(long = "scope")]
    pub file_scope: Vec<String>,
    /// Replace all acceptance criteria (repeatable).
    #[arg(long = "accept")]
    pub acceptance: Vec<String>,
    /// Replace all labels (repeatable).
    #[arg(long = "label")]
    pub labels: Vec<String>,
    #[arg(long, conflicts_with = "clear_estimate")]
    pub estimate: Option<String>,
    #[arg(long)]
    pub clear_estimate: bool,
    #[arg(long, conflicts_with = "clear_parent")]
    pub parent: Option<IssueId>,
    #[arg(long)]
    pub clear_parent: bool,
}

#[derive(Subcommand, Debug)]
pub enum DepCmd {
    /// `<id>` depends on `<on>`.
    Add { id: IssueId, on: IssueId },
    /// Remove the edge `<id>` -> `<on>`.
    Rm { id: IssueId, on: IssueId },
}

#[derive(Args, Debug)]
pub struct CommentArgs {
    pub id: IssueId,
    /// QUESTION|ANSWER|DECISION|HANDOFF|BLOCKER|STATUS|FYI
    #[arg(long = "type")]
    pub kind: CommentType,
    /// Addressee lane: an issue id, `all` or `human`.
    #[arg(long, default_value = "all")]
    pub to: String,
    #[arg(long, conflicts_with = "body_file")]
    pub body: Option<String>,
    #[arg(long)]
    pub body_file: Option<PathBuf>,
    #[arg(long)]
    pub reply_to: Option<i64>,
}

#[derive(Subcommand, Debug)]
pub enum MergeCmd {
    /// Queue an issue's branch (`feat/<id>`). Requires a verified (`succeeded`) run unless `--force`.
    Enqueue {
        id: IssueId,
        /// Queue even without a verified run (operator only; the merge still re-checks scope and gates).
        #[arg(long)]
        force: bool,
    },
    /// The queue in FIFO order.
    List,
    /// Process queued items: rebase onto the default branch, run gates, fast-forward.
    Tick {
        /// Process at most one item.
        #[arg(long)]
        once: bool,
    },
    /// Re-queue a failed or blocked item.
    Retry { id: IssueId },
    /// Give one issue one more review round and send its worker back with the last findings. The
    /// owner's alone; `[review] max_rounds` stays as it is.
    ExtraRound { id: IssueId },
    /// Drop a pending item (the issue can be enqueued again later).
    Skip { id: IssueId },
    /// Every recorded validation of an issue (worker verification, queue gates, main gates), newest first.
    History { id: IssueId },
}

#[derive(Subcommand, Debug)]
pub enum HookCmd {
    /// PreToolUse: deny edits outside the issue's file scope or worktree.
    PreTool,
    /// PostToolUse: count tool calls, record session, enforce max_tool_calls.
    PostTool,
    /// Stop: block once until `klobuk issue finish` ran.
    Stop,
    /// PermissionRequest: record the call, wait for the owner's answer and return it.
    Permission,
    /// statusLine: record cost from Claude's estimate, enforce budget.
    Status,
}

#[derive(Subcommand, Debug)]
pub enum GhCmd {
    /// Create a GitHub issue per local issue (marker in the body, label `gh:#n` locally) and
    /// close the ones that are done or cancelled here. One way: GitHub never changes local state.
    Sync {
        /// Report what would change, call nothing that writes.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum MethodCmd {
    /// Shipped and repo-local methodologies; `*` marks the one in `[methodology] name`.
    List,
    /// Parse `<dir>/manifest.toml` and check its stages and referenced files.
    Validate { dir: PathBuf },
}

#[derive(Subcommand, Debug)]
pub enum PlanCmd {
    /// Create an epic + one issue per `### Task N:` heading (deps, file scope and acceptance from the text).
    Import {
        file: PathBuf,
        /// Parse and print, write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Do not create a parent epic.
        #[arg(long)]
        no_epic: bool,
        /// auto | md-tasks | spec-kit
        #[arg(long, default_value = "auto")]
        format: PlanFormat,
    },
    /// Idea → PRD → issues via headless Claude (`[planner]` in config); artifacts under `.factory/plan/<slug>/`.
    New {
        /// Markdown/text file with the idea or brainstorm.
        #[arg(long)]
        from: PathBuf,
        /// Generate artifacts, create no issues.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        no_epic: bool,
        /// Plan folder name (default: slug of the PRD title).
        #[arg(long)]
        slug: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum LaneCmd {
    /// Active claims with worktree existence.
    List,
    /// Report claims whose worktree directory is missing (`stale`).
    Check,
    /// Remove the worktree of a finished lane (branch kept; refuses claimed, dirty or unmerged lanes).
    Clean {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<IssueId>,
        /// Clean every finished lane under the worktrees directory; a refused lane is reported, not an error.
        #[arg(long)]
        all: bool,
        /// Run every check but remove nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermitAnswer {
    Once,
    Run,
    Deny,
}

#[derive(Subcommand, Debug)]
pub enum RunCmd {
    /// Deterministic allocation plan: which ready issues can start now and why the rest wait.
    Plan,
    /// Claim the issue, create its worktree and launch a worker in the runtime (Herdr workspace).
    Start {
        id: IssueId,
        /// `inputs_hash` from `klobuk run plan`; refuses to start if the plan changed since.
        #[arg(long)]
        approve: Option<String>,
    },
    /// All runs (active and finished).
    List,
    /// Latest run of an issue plus the live agent state.
    Show { id: IssueId },
    /// Print the archived report of an issue (the newest attempt that has one).
    Report {
        id: IssueId,
        /// The report of this attempt of the issue instead of the newest.
        #[arg(long, value_name = "N")]
        attempt: Option<i64>,
        /// Print only the path of the archived report.
        #[arg(long)]
        path: bool,
        /// List every archived file of the issue, oldest first: reports, review checklists and review
        /// briefs (the attempt of a brief is the attempt of the reviewer's run).
        #[arg(long, conflicts_with_all = ["attempt", "path"])]
        list: bool,
    },
    /// Send a prompt to the worker (also unblocks a `blocked` run).
    Reply {
        id: IssueId,
        text: String,
        /// Raise the run's budget to this many USD first (like `run budget`), then send the prompt.
        #[arg(long, value_name = "USD")]
        budget: Option<f64>,
    },
    /// Answer a permission request of a worker; without arguments, list the waiting ones.
    Permit {
        /// Number of the request, as the list, the reminders and the TUI show it.
        #[arg(requires = "answer")]
        id: Option<i64>,
        /// once: this call; run: this and every identical call of the run; deny: refuse it.
        answer: Option<PermitAnswer>,
        /// With deny: the sentence the worker receives as the reason.
        reason: Option<String>,
    },
    /// Set the budget (USD) of the issue's latest run; an `over_budget` run goes back to `working`.
    Budget { id: IssueId, usd: f64 },
    /// Send logical keys (`enter`, `esc`, `down`, `y`, `ctrl+c`, …) to the worker pane.
    Keys {
        id: IssueId,
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Remind the worker about the finish ritual.
    Nudge { id: IssueId },
    /// Stop the worker, release the claim, close the workspace; the worktree is kept.
    Abort { id: IssueId },
    /// Rerun the verification `watch` does (scope, clean tree, gates) for a failed or finished run; on success enqueue the merge.
    Verify { id: IssueId },
    /// Poll active runs: post BLOCKERs for waiting agents, verify finished work, enqueue merges.
    Watch {
        /// One pass (the default for now; `klobuk serve` loops).
        #[arg(long)]
        once: bool,
    },
}
