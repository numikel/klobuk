//! `klobuk repo init|status`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use klobuk_core::config::LimitsCfg;
use klobuk_core::limits::{countdown, local_time, Source, WindowKind};
use klobuk_core::{is_valid_prefix, Config, Issue, IssueFilter, IssueId, IssueStore, Status};
use klobuk_store::serve_pulse::fmt_age;
use klobuk_store::SqliteStore;
use serde::Serialize;

use crate::cli::{Cli, InitArgs, RepoCmd};
use crate::commands::export::EXPORT_FILE;
use crate::ctx::{self, Ctx, CONFIG_FILE, DB_FILE, FACTORY_DIR};
use crate::git;
use crate::output::{AppError, Rendered};
use crate::usage_probe::last_failure;
use crate::worker::files_outside_scope;

/// Lines `klobuk repo init` guarantees in `.gitignore` and `.git/info/exclude`.
pub const IGNORE_LINES: &[&str] = &[
    ".factory/factory.db",
    ".factory/factory.db-wal",
    ".factory/factory.db-shm",
    ".factory/runs/",
    ".factory/plan/",
    ".worktrees/",
    "CLAUDE.local.md",
    ".claude/settings.local.json",
];

pub fn run(cli: &Cli, cmd: &RepoCmd) -> Result<Rendered, AppError> {
    match cmd {
        RepoCmd::Init(args) => init(cli, args),
        RepoCmd::Status => status(&Ctx::load(cli)?),
        RepoCmd::Doctor => super::doctor::run(cli),
    }
}

/// Tracked files of the main checkout with uncommitted changes. The merge queue blocks a branch that
/// changes one of them, or with the `github` target cannot pull it once merged, and one outside
/// `.factory/` stops every branch ([`Blocks`]), so klobuk says it before a worker has finished. It only
/// warns: nothing is committed and nothing is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Uncommitted {
    pub files: Vec<String>,
    /// `git add` and `git commit`, one command each: PowerShell 5.1 has no `&&`. They name the files,
    /// or take every tracked change when a name cannot be typed safely or `git add` would refuse it.
    pub commands: [String; 2],
    /// What it means, then the commands, one per line.
    pub message: String,
    /// The `files` `git add` cannot be given ([`git::Change::gone`]).
    #[serde(skip)]
    gone: Vec<String>,
    /// `[merge] target = "github"`: the branch is merged on GitHub and the main checkout only pulls.
    #[serde(skip)]
    github: bool,
}

/// What the queue cannot do while the files stay uncommitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blocks {
    /// A file outside `.factory/`: no fast-forward and no pull of main (`blocking_dirty`).
    Everything,
    /// Factory files, `local` target: a branch that changes one is not merged.
    Merge,
    /// Factory files, `github` target: the pull request is merged, but main cannot pull it.
    Pull,
}

/// The commit of the suggested commands, and the two that take every tracked change.
const COMMIT: &str = "git commit -m \"chore: commit local changes\"";

/// The short form for a screen with no room for the names.
pub fn all_changes_commands() -> [String; 2] {
    ["git add -u".to_string(), COMMIT.to_string()]
}

impl Uncommitted {
    /// `None` when `files` is empty. All of them are taken to be addable by name.
    #[cfg(test)]
    pub fn new(files: Vec<String>) -> Option<Uncommitted> {
        Uncommitted::build(files, Vec::new(), false)
    }

    pub fn blocks(&self) -> Blocks {
        blocks(&self.files, self.github)
    }

    /// The warning that names a task and the uncommitted files its file scope holds.
    pub fn blocked_message(&self, issue: &IssueId, files: &str) -> String {
        let consequence = match self.blocks() {
            Blocks::Pull => "the main checkout cannot pull its merged branch unless you commit first",
            Blocks::Everything | Blocks::Merge => "its merge will be blocked unless you commit first",
        };
        format!("{issue}: its file scope holds the uncommitted {files}; {consequence}")
    }

    #[cfg(test)]
    pub fn on_github(self) -> Uncommitted {
        Uncommitted::build(self.files, self.gone, true).expect("it holds files")
    }

    /// The same about those files `keep` accepts.
    pub fn only(&self, keep: impl Fn(&str) -> bool) -> Option<Uncommitted> {
        let kept = |list: &[String]| list.iter().filter(|f| keep(f)).cloned().collect();
        Uncommitted::build(kept(&self.files), kept(&self.gone), self.github)
    }

    fn build(files: Vec<String>, gone: Vec<String>, github: bool) -> Option<Uncommitted> {
        if files.is_empty() {
            return None;
        }
        // one name that cannot be typed, or that `git add` would refuse, and no name goes into a
        // command: `git add -u` takes a staged removal as it is
        let named = gone.is_empty().then(|| files.iter().map(|f| quoted(f)).collect());
        let commands = match named.flatten() {
            Some::<Vec<String>>(paths) => {
                let paths = paths.join(" ");
                [format!("git add {paths}"), format!("{COMMIT} -- {paths}")]
            }
            None => all_changes_commands(),
        };
        let (which, until) = if files.len() == 1 {
            ("this file", "it is")
        } else {
            ("one of these files", "they are")
        };
        let consequence = match blocks(&files, github) {
            Blocks::Everything => {
                format!("No branch will be merged into the main checkout until {until} committed.")
            }
            Blocks::Merge => {
                format!("A branch that changes {which} will not be merged until {until} committed.")
            }
            Blocks::Pull => format!(
                "The main checkout cannot pull a merged branch that changes {which} until {until} committed."
            ),
        };
        let message = format!(
            "uncommitted changes to tracked files in the main checkout: {}\n{consequence} Commit in the \
             repository root:\n  {}\n  {}",
            listed(&files),
            commands[0],
            commands[1]
        );
        Some(Uncommitted {
            files,
            commands,
            message,
            gone,
            github,
        })
    }
}

/// The factory's own files do not stop a fast-forward or a pull; any other modified tracked file does
/// (`blocking_dirty` in `klobuk-vcs`).
fn blocks(files: &[String], github: bool) -> Blocks {
    let factory = format!("{FACTORY_DIR}/");
    if files.iter().any(|f| !f.starts_with(&factory)) {
        Blocks::Everything
    } else if github {
        Blocks::Pull
    } else {
        Blocks::Merge
    }
}

/// `path` as an argument that PowerShell and bash read the same way; `None` when no spelling is safe
/// in both (the name comes from the repository, and the owner pastes the command into a shell).
fn quoted(path: &str) -> Option<String> {
    // a leading `-` is an option and a leading `:` a pathspec, quoted or not
    if path.starts_with(['-', ':']) || path.chars().any(char::is_control) {
        return None;
    }
    if path.chars().all(|c| c.is_alphanumeric() || "._/-".contains(c)) {
        return Some(path.to_string());
    }
    // PowerShell takes the typographic quotes for quotes too; Windows PowerShell 5.1 loses a `"`
    if !path.contains(['\'', '\u{2018}', '\u{2019}', '\u{201a}', '\u{201b}', '"']) {
        return Some(format!("'{path}'"));
    }
    let expands = ['$', '`', '"', '\\', '!', '\u{201c}', '\u{201d}', '\u{201e}'];
    (!path.contains(expands)).then(|| format!("\"{path}\""))
}

/// The names as one line of text: a control character in a name must not start a line of its own.
pub fn listed(files: &[String]) -> String {
    files.join(", ").replace(char::is_control, "?")
}

/// [`listed`] for a screen with little room: the first `max` names, then how many more there are.
pub fn listed_first(files: &[String], max: usize) -> String {
    let mut text = listed(&files[..files.len().min(max)]);
    if files.len() > max {
        text.push_str(&format!(" (+{} more)", files.len() - max));
    }
    text
}

/// The files a merge can trip over: every uncommitted tracked file of `root`, but the issue export only
/// when the scope of an open issue names it (klobuk rewrites it on its own).
pub fn uncommitted(root: &Path, config: &Config, issues: &[Issue]) -> Result<Option<Uncommitted>, AppError> {
    let export = format!("{FACTORY_DIR}/{EXPORT_FILE}");
    let mut changes = git::uncommitted_tracked(root)?;
    changes.retain(|c| {
        c.path != export
            || issues
                .iter()
                .filter(|i| !i.status.is_terminal())
                .any(|i| !scope_matches(std::slice::from_ref(&c.path), &i.file_scope).is_empty())
    });
    let gone = changes
        .iter()
        .filter(|c| c.gone)
        .map(|c| c.path.clone())
        .collect();
    Ok(Uncommitted::build(
        changes.into_iter().map(|c| c.path).collect(),
        gone,
        config.merge.target == "github",
    ))
}

/// Those of `files` the file scope names. An empty scope names none.
fn scope_matches(files: &[String], scope: &[String]) -> Vec<String> {
    if scope.is_empty() {
        return Vec::new();
    }
    let outside = files_outside_scope(files, scope);
    files.iter().filter(|f| !outside.contains(f)).cloned().collect()
}

/// A dispatched task whose file scope holds an uncommitted file: its merge is heading for a block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlockedMerge {
    pub issue: IssueId,
    pub files: Vec<String>,
    pub message: String,
}

/// What [`uncommitted`] means for the task `issue`; `None` when its scope names none of the files.
pub fn blocked_merge(found: Option<&Uncommitted>, issue: &Issue) -> Option<BlockedMerge> {
    let found = found?;
    let files = scope_matches(&found.files, &issue.file_scope);
    if files.is_empty() {
        return None;
    }
    let message = found.blocked_message(&issue.id, &listed(&files));
    Some(BlockedMerge {
        issue: issue.id.clone(),
        files,
        message,
    })
}

/// [`uncommitted`] for a command that starts work. A check that fails is said on stderr and never
/// stops the command.
pub fn check_uncommitted(ctx: &Ctx) -> Option<Uncommitted> {
    let found = ctx
        .store
        .list_issues(&IssueFilter::default())
        .map_err(AppError::from)
        .and_then(|issues| uncommitted(&ctx.root, &ctx.config, &issues));
    found.unwrap_or_else(|e| {
        eprintln!(
            "klobuk: cannot check the main checkout for uncommitted files: {}",
            e.message
        );
        None
    })
}

/// The warning as `run start` and `serve` print it: the named merges first, then the files and commands.
pub fn warning_text(found: &Uncommitted, blocked: &[BlockedMerge]) -> String {
    let mut text = String::from("WARNING: ");
    for b in blocked {
        text.push_str(&format!("{}\nWARNING: ", b.message));
    }
    text.push_str(&found.message);
    text
}

#[derive(Serialize)]
struct InitResult {
    root: String,
    prefix: String,
    db: String,
    created: bool,
}

/// Creates `.factory/` or adopts an existing (committed) `config.toml`, registers the repository
/// in the database when that has not happened yet, and guarantees the ignore lines. Idempotent.
fn init(cli: &Cli, args: &InitArgs) -> Result<Rendered, AppError> {
    let root = git::locate_root(&ctx::start_dir(cli)?)?;
    if root.to_string_lossy().contains(' ') {
        return Err(AppError::validation(format!(
            "repository path `{}` contains a space; worker arguments are passed unquoted",
            root.display()
        )));
    }
    let factory_dir = root.join(FACTORY_DIR);
    let config_path = factory_dir.join(CONFIG_FILE);
    let (prefix, default_branch) = if config_path.exists() {
        let raw = fs::read_to_string(&config_path)?;
        let cfg = Config::from_toml(raw.trim_start_matches('\u{feff}'))?;
        if let Some(wanted) = args.prefix.as_deref() {
            if wanted != cfg.repo.prefix {
                return Err(AppError::validation(format!(
                    "{FACTORY_DIR}/{CONFIG_FILE} already sets prefix `{}`; drop --prefix or edit the file",
                    cfg.repo.prefix
                )));
            }
        }
        (cfg.repo.prefix, cfg.repo.default_branch)
    } else {
        let prefix = args.prefix.as_deref().unwrap_or("kb");
        if !is_valid_prefix(prefix) {
            return Err(AppError::validation(format!(
                "prefix `{prefix}` must match ^[a-z][a-z0-9]{{0,15}}$"
            )));
        }
        fs::create_dir_all(&factory_dir)?;
        write_utf8(&config_path, &Config::default_toml_with_prefix(prefix))?;
        (prefix.to_string(), "main".to_string())
    };
    let db_path = factory_dir.join(DB_FILE);
    let store = SqliteStore::open(&db_path)?;
    let created = match store.repo() {
        Ok(_) => false,
        Err(_) => {
            store.init_repo(
                &root.to_string_lossy().replace('\\', "/"),
                &prefix,
                &default_branch,
            )?;
            true
        }
    };
    ensure_lines(&root.join(".gitignore"), IGNORE_LINES)?;
    ensure_lines(
        &git::common_dir(&root)?.join("info").join("exclude"),
        IGNORE_LINES,
    )?;
    let res = InitResult {
        root: root.to_string_lossy().replace('\\', "/"),
        prefix,
        db: db_path.to_string_lossy().replace('\\', "/"),
        created,
    };
    let text = if created {
        format!("initialised {} (prefix {})", res.root, res.prefix)
    } else {
        format!("already initialised {} (prefix {})", res.root, res.prefix)
    };
    Rendered::new(&res, text)
}

fn write_utf8(path: &Path, content: &str) -> Result<(), AppError> {
    let mut f = fs::File::create(path)?;
    f.write_all(content.replace("\r\n", "\n").as_bytes())?;
    Ok(())
}

/// Appends each missing line (exact match) to `path`, creating it if needed. Keeps existing content.
fn ensure_lines(path: &Path, lines: &[&str]) -> Result<(), AppError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let existing = fs::read_to_string(path).unwrap_or_default();
    let have: std::collections::HashSet<&str> = existing.lines().map(str::trim).collect();
    let missing: Vec<&str> = lines.iter().copied().filter(|l| !have.contains(l)).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut out = existing.clone();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() {
        out.push_str("# klobuk\n");
    }
    for l in missing {
        out.push_str(l);
        out.push('\n');
    }
    write_utf8(path, &out)
}

#[derive(Serialize)]
struct StatusResult {
    root: String,
    prefix: String,
    next_seq: i64,
    counts: BTreeMap<String, usize>,
    claims: usize,
    lane: String,
    /// The latest reading of the account's usage limits; `null` when neither a session nor the probe
    /// has reported one.
    limits: Option<BTreeMap<&'static str, WindowStatus>>,
    /// Why the newest usage probe brought nothing; `null` when it did not fail or none ran.
    probe_failure: Option<String>,
}

#[derive(Serialize)]
struct WindowStatus {
    used_percentage: f64,
    /// Unix epoch seconds.
    resets_at: i64,
    /// Seconds since the API response the reading came with, or since the probe.
    age_s: i64,
    /// `session` (the status line of a factory session) or `probe` (`claude -p /usage`).
    source: &'static str,
    /// The window has reset since: the reading no longer counts.
    reset_passed: bool,
    /// The reading says something now (not reset, and young enough or at its level).
    known: bool,
}

/// Both windows of the reading on disk, as far as it has them, and the line that says the same.
fn usage(
    cfg: &LimitsCfg,
    failure: Option<(String, i64)>,
) -> (Option<BTreeMap<&'static str, WindowStatus>>, String) {
    let now = ctx::local_now();
    let unix = now.unix_timestamp();
    let nothing = || {
        let failed = failure.as_ref().map_or_else(String::new, |(why, at)| {
            format!(" (probe failed {} ago: {why})", fmt_age((unix - at).max(0)))
        });
        (None, format!("usage limits: no reading{failed}"))
    };
    let Some(reading) = ctx::limits_path().and_then(|p| ctx::read_limits(&p)) else {
        return nothing();
    };
    let mut windows = BTreeMap::new();
    let mut lines = Vec::new();
    for (kind, name) in [
        (WindowKind::FiveHour, "five_hour"),
        (WindowKind::Weekly, "seven_day"),
    ] {
        let Some(w) = reading.window(kind) else {
            continue;
        };
        let age_s = (unix - w.observed_at).max(0);
        let reset_passed = w.resets_at <= unix;
        let when = if reset_passed {
            "reset since".to_string()
        } else {
            let left = countdown(w.resets_at - unix);
            format!("resets in {left}, at {}", local_time(w.resets_at, now))
        };
        lines.push(format!(
            "{} window {:.0}% used, {when} (read {} ago by {})",
            kind.label(),
            w.used_percentage,
            fmt_age(age_s),
            match w.source {
                Source::Session => "a session",
                Source::Probe => "the probe",
            }
        ));
        windows.insert(
            name,
            WindowStatus {
                used_percentage: w.used_percentage,
                resets_at: w.resets_at,
                age_s,
                source: w.source.label(),
                reset_passed,
                known: reading.counted(kind, cfg, unix).is_some(),
            },
        );
    }
    if windows.is_empty() {
        return nothing();
    }
    let unknown = if windows.values().any(|w| w.known) {
        String::new()
    } else {
        let line = ctx::limits_line(Some(&reading), cfg, unix, failure.clone());
        format!("{}; ", line.text.trim_start_matches("limits: "))
    };
    (
        Some(windows),
        format!("usage limits: {unknown}{}", lines.join("; ")),
    )
}

fn status(ctx: &Ctx) -> Result<Rendered, AppError> {
    let repo = ctx.store.repo()?;
    let issues = ctx.store.list_issues(&IssueFilter::default())?;
    let mut counts: BTreeMap<String, usize> = Status::ALL.iter().map(|s| (s.to_string(), 0)).collect();
    for i in &issues {
        *counts.entry(i.status.to_string()).or_default() += 1;
    }
    let claims = ctx.store.active_claims()?.len();
    let failure = ctx::limits_path().and_then(|p| last_failure(&p));
    let probe_failure = failure.as_ref().map(|(why, _)| why.clone());
    let (limits, usage_line) = usage(&ctx.config.limits, failure);
    let res = StatusResult {
        root: ctx.root.to_string_lossy().replace('\\', "/"),
        prefix: repo.id_prefix.clone(),
        next_seq: repo.next_seq,
        counts,
        claims,
        lane: ctx.lane.clone(),
        limits,
        probe_failure,
    };
    let mut text = format!(
        "root: {}\nprefix: {}\nnext_seq: {}\n",
        res.root, res.prefix, res.next_seq
    );
    text.push_str("counts:");
    for s in Status::ALL {
        text.push_str(&format!(" {}={}", s, res.counts[&s.to_string()]));
    }
    text.push_str(&format!(
        "\nclaims: {}\nlane: {}\n{usage_line}",
        res.claims, res.lane
    ));
    Rendered::new(&res, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_commands_quote_a_path_so_that_powershell_and_bash_read_it_the_same_way() {
        for (path, argument) in [
            ("src/lib.rs", "src/lib.rs"),
            ("docs/a b.md", "'docs/a b.md'"),
            ("notes/$draft.md", "'notes/$draft.md'"),
            ("notes/owner's.md", "\"notes/owner's.md\""),
            // PowerShell reads a typographic quote as a quote too
            ("notes/a\u{2019}; calc; .md", "\"notes/a\u{2019}; calc; .md\""),
        ] {
            let found = Uncommitted::new(vec![path.to_string()]).unwrap();
            assert_eq!(found.commands[0], format!("git add {argument}"));
        }
    }

    /// `ff_merge` refuses every branch while a tracked file outside `.factory/` is uncommitted.
    #[test]
    fn the_message_says_how_much_an_uncommitted_file_blocks() {
        let message = |files: &[&str]| {
            let files = files.iter().map(ToString::to_string).collect();
            Uncommitted::new(files).unwrap().message
        };
        let own = message(&[".factory/config.toml"]);
        assert!(
            own.contains("A branch that changes this file will not be merged until it is committed."),
            "{own}"
        );
        assert!(!own.contains("No branch"), "{own}");
        for (files, until) in [
            (&["README.txt"][..], "it is"),
            (&[".factory/config.toml", "README.txt"][..], "they are"),
        ] {
            let text = message(files);
            let said = format!("No branch will be merged into the main checkout until {until} committed.");
            assert!(text.contains(&said), "{text}");
        }
    }

    #[test]
    fn a_path_no_spelling_is_safe_for_never_reaches_a_command() {
        for path in [
            "a'; calc; $x.md",
            "a'b`c.md",
            "a\u{2019}b'$c.md",
            "say \"hi\".md",
            "-n.md",
            ":(top).md",
            "a\nrm -rf x",
        ] {
            let found = Uncommitted::new(vec!["src/lib.rs".to_string(), path.to_string()]).unwrap();
            assert_eq!(
                found.commands,
                ["git add -u", "git commit -m \"chore: commit local changes\""],
                "{path:?}"
            );
            // a line break in a name cannot make a line that looks like a command
            assert!(
                !found.message.lines().any(|l| l.trim_start().starts_with("rm ")),
                "{}",
                found.message
            );
        }
    }
}
