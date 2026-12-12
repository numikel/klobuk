//! `klobuk repo init|status`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;

use klobuk_core::config::LimitsCfg;
use klobuk_core::limits::{countdown, local_time, Source, WindowKind};
use klobuk_core::{is_valid_prefix, Config, IssueFilter, IssueStore, Status};
use klobuk_store::serve_pulse::fmt_age;
use klobuk_store::SqliteStore;
use serde::Serialize;

use crate::cli::{Cli, InitArgs, RepoCmd};
use crate::ctx::{self, Ctx, CONFIG_FILE, DB_FILE, FACTORY_DIR};
use crate::git;
use crate::output::{AppError, Rendered};
use crate::usage_probe::last_failure;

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
