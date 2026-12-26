//! Per-invocation context: repository root, config, store and lane.

use std::collections::hash_map::DefaultHasher;
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use klobuk_core::config::{AfterReset, LimitsCfg};
use klobuk_core::limits::{self, countdown, Brake, Pause, Reading, Source, Stored, WindowKind};
use klobuk_core::{lane, Config, IssueStore};
use klobuk_store::serve_pulse::fmt_age;
use klobuk_store::SqliteStore;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{OffsetDateTime, UtcOffset};

use crate::cli::Cli;
use crate::commands::hook::ENV_RUN;
use crate::git;
use crate::keep_awake;
use crate::output::AppError;
use crate::telemetry;
use crate::usage_probe::Probe;

pub const FACTORY_DIR: &str = ".factory";
pub const CONFIG_FILE: &str = "config.toml";
pub const DB_FILE: &str = "factory.db";
pub const ENV_ISSUE: &str = "KLOBUK_ISSUE";

pub struct Ctx {
    pub root: PathBuf,
    pub config: Config,
    pub store: SqliteStore,
    pub lane: String,
    /// The usage reading the brake is judged on. Only `klobuk serve` sets it: `None` (every one-shot
    /// command) means nothing is held back.
    pub limits_file: Option<LimitsFile>,
}

/// Where the usage reading is, and how to ask for one while no session reports.
pub struct LimitsFile {
    pub path: PathBuf,
    pub probe: Option<Probe>,
}

/// Where to start looking for the repository: `--repo` or the current directory.
pub fn start_dir(cli: &Cli) -> Result<PathBuf, AppError> {
    match &cli.repo {
        Some(p) => Ok(p.clone()),
        None => std::env::current_dir().map_err(|e| AppError::io(format!("current dir: {e}"))),
    }
}

/// The issue a worker process belongs to: `KLOBUK_ISSUE`, else the issue of the run in `KLOBUK_RUN`.
/// `None` for the orchestrator and the human, who run with neither variable set.
fn worker_issue(store: &SqliteStore) -> Option<String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    env(ENV_ISSUE).or_else(|| {
        let run = store.get_run(env(ENV_RUN)?.trim()).ok()??;
        Some(run.issue_id.to_string())
    })
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

impl Ctx {
    pub fn load(cli: &Cli) -> Result<Ctx, AppError> {
        let root = git::locate_root(&start_dir(cli)?)?;
        let factory_dir = root.join(FACTORY_DIR);
        let config_path = factory_dir.join(CONFIG_FILE);
        if !config_path.exists() {
            return Err(AppError::not_found(format!(
                "no {} in {} (run `klobuk repo init`)",
                config_path.strip_prefix(&root).unwrap_or(&config_path).display(),
                root.display()
            )));
        }
        let raw = std::fs::read_to_string(&config_path)?;
        let mut config = Config::from_toml(raw.trim_start_matches('\u{feff}'))?;
        if let Some(notice) = config.apply_legacy_aliases() {
            telemetry::warn(&format!("klobuk: {notice}"));
        }
        let db_path = factory_dir.join(DB_FILE);
        let store = SqliteStore::open(&db_path)?;
        let cwd = std::env::current_dir().map_err(|e| AppError::io(format!("current dir: {e}")))?;
        let worker_issue = worker_issue(&store);
        let lane = lane::resolve(
            cli.lane.as_deref(),
            worker_issue.as_deref(),
            &canonical(&cwd),
            &canonical(&root),
            &config.repo.worktrees_dir,
        )
        .map_err(|e| AppError::usage(e.to_string()))?;
        Ok(Ctx {
            root,
            config,
            store,
            lane,
            limits_file: None,
        })
    }

    /// What the usage limits allow right now: the file and the reserves are read at every call. With
    /// `limits.after_reset = "wait"` a pause is written down and stays until [`Ctx::release_hold`].
    /// It never probes: this is the form for reporting; [`Ctx::pause`] and
    /// [`Ctx::may_start_session`] are asked before account usage is spent.
    pub fn brake(&self) -> Brake {
        let Some(LimitsFile { path, .. }) = &self.limits_file else {
            return Brake::Open;
        };
        let cfg = &self.config.limits;
        let judged = limits::judge(
            read_limits(path).as_ref(),
            cfg,
            OffsetDateTime::now_utc().unix_timestamp(),
        );
        let off = cfg.five_hour_reserve_pct == 0 && cfg.weekly_reserve_pct == 0;
        if cfg.after_reset == AfterReset::Resume || off {
            self.release_hold();
            return judged;
        }
        match judged {
            Brake::Paused(p) => {
                let p = Pause {
                    until_resumed: true,
                    ..p
                };
                self.hold(&p);
                Brake::Paused(p)
            }
            other => self.held().map_or(other, Brake::Paused),
        }
    }

    fn hold_path(&self) -> PathBuf {
        self.root.join(FACTORY_DIR).join(HOLD_FILE)
    }

    fn held(&self) -> Option<Pause> {
        serde_json::from_str(&std::fs::read_to_string(self.hold_path()).ok()?).ok()
    }

    fn hold(&self, pause: &Pause) {
        if self.held().as_ref() == Some(pause) {
            return;
        }
        if let Err(e) = write_json(&self.hold_path(), pause) {
            telemetry::warn(&format!(
                "klobuk: cannot keep the pause for the usage limits, a reset will end it: {e}"
            ));
        }
    }

    /// Ends a pause that waits for the owner. A window still at its level pauses again at once.
    pub fn release_hold(&self) {
        match std::fs::remove_file(self.hold_path()) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                telemetry::warn(&format!(
                    "klobuk: cannot end the held pause for the usage limits: {e}"
                ));
            }
            _ => {}
        }
    }

    /// Asks the usage probe first when the reading leaves the limits unknown. A held pause stands
    /// whatever the answer, so it is not asked for one.
    fn refresh_reading(&self) {
        let Some(LimitsFile {
            path,
            probe: Some(probe),
        }) = &self.limits_file
        else {
            return;
        };
        let cfg = &self.config.limits;
        if cfg.after_reset == AfterReset::Wait && self.held().is_some() {
            return;
        }
        probe.refresh(path, cfg, OffsetDateTime::now_utc().unix_timestamp());
    }

    /// The pause in force, if any, asked before something is sent to a worker.
    pub fn pause(&self) -> Option<Pause> {
        self.refresh_reading();
        self.brake().pause()
    }

    /// Whether the loop may start one more session (a worker or a reviewer) now: not on a low battery
    /// (see `keep_awake::battery_wait`), and as the usage limits allow.
    pub fn may_start_session(&self) -> Result<bool, AppError> {
        if keep_awake::battery_wait().is_some() {
            return Ok(false);
        }
        self.refresh_reading();
        let brake = self.brake();
        if brake == Brake::Open {
            return Ok(true);
        }
        let active = crate::commands::run::active_run_counts(self)?;
        Ok(brake.may_start(active.workers + active.reviewers))
    }

    /// `agent:<lane>`, `orchestrator` or `human` — the author string for comments and events.
    pub fn author(&self) -> String {
        match self.lane.as_str() {
            klobuk_core::LANE_ORCHESTRATOR | klobuk_core::LANE_HUMAN => self.lane.clone(),
            l => format!("agent:{l}"),
        }
    }
}

/// Hash of a config file's text; equal text gives an equal hash within one process.
fn content_hash(raw: &str) -> u64 {
    let mut h = DefaultHasher::new();
    raw.hash(&mut h);
    h.finish()
}

/// Reads and parses the config file; the error is a message fit for a warning.
fn read_config(path: &Path) -> (u64, Result<Config, String>) {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            // The notice already went out when `Ctx::load` read the file; a refresh maps the alias silently.
            let parsed = Config::from_toml(raw.trim_start_matches('\u{feff}'))
                .map(|mut c| {
                    c.apply_legacy_aliases();
                    c
                })
                .map_err(|e| e.to_string());
            (content_hash(&raw), parsed)
        }
        Err(e) => {
            let msg = format!("cannot read {}: {e}", path.display());
            (content_hash(&msg), Err(msg))
        }
    }
}

/// Lets a long-running command (`klobuk serve`) pick up edits of `.factory/config.toml` between ticks.
///
/// A parse or validation error keeps the config the context already has. It is reported only the
/// first time a given content is seen, so a broken file does not repeat the warning on every tick;
/// changing the file again is noticed on the next refresh because the content hash differs.
pub struct ConfigWatch {
    path: PathBuf,
    /// Hash of the last content looked at, whether it was applied or rejected.
    seen: u64,
}

impl ConfigWatch {
    /// Starts watching with the content on disk now (what `Ctx::load` has just applied).
    pub fn new(ctx: &Ctx) -> ConfigWatch {
        let path = ctx.root.join(FACTORY_DIR).join(CONFIG_FILE);
        let (seen, _) = read_config(&path);
        ConfigWatch { path, seen }
    }

    /// Re-reads the file. A changed, valid config replaces `ctx.config` (returns `None`); changed
    /// but unusable content returns a warning and leaves the previous config in force.
    pub fn refresh(&mut self, ctx: &mut Ctx) -> Option<String> {
        let (hash, parsed) = read_config(&self.path);
        if hash == self.seen {
            return None;
        }
        self.seen = hash;
        match parsed {
            Ok(config) => {
                ctx.config = config;
                None
            }
            Err(msg) => Some(format!(
                "{CONFIG_FILE} changed but is not usable, keeping the previous config: {msg}"
            )),
        }
    }
}

// ---- the usage reading ----

/// Name of the usage reading, next to the private file: one for all repositories of this user.
pub const LIMITS_FILE: &str = "limits.json";
/// The pause a loop holds until its owner resumes it, inside the factory directory of the repository.
const HOLD_FILE: &str = "runs/limits-hold.json";

/// Where the usage reading lives: next to the private file (so `KLOBUK_PRIVATE_FILE` moves both).
/// `None` when no variable names that directory.
pub fn limits_path() -> Option<PathBuf> {
    // unit tests run in this process and must never see the real user's reading
    if cfg!(test) && process_env(ENV_PRIVATE_FILE).is_none() {
        return None;
    }
    limits_path_with(Os::current(), &process_env)
}

fn limits_path_with(os: Os, env: Env) -> Option<PathBuf> {
    private_path(os, env).map(|p| p.with_file_name(LIMITS_FILE))
}

/// The reading on disk; `None` when there is none or the file is broken.
pub fn read_limits(path: &Path) -> Option<Reading> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// The reading with the sessions that report it; `None` when there is none or the file is broken.
fn read_stored(path: &Path) -> Option<Stored> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// Adds `newer` to the reading on disk.
pub fn record_limits(path: &Path, newer: Reading) -> std::io::Result<()> {
    let mut stored = read_stored(path).unwrap_or_default();
    stored.reading = std::mem::take(&mut stored.reading).updated(newer);
    write_json(path, &stored)
}

/// Takes one status line run into the reading on disk (see [`Stored::report`]).
// shortcut: two sessions that report in the same instant keep only one of the two updates (a lost
// session mark makes its next timer run look like a response, at most one refresh interval late),
// upgrade to a lock file if a window is ever seen lagging behind what the sessions report.
pub fn record_status(path: &Path, input: &Value, now: i64) -> std::io::Result<()> {
    let before = read_stored(path);
    let mut stored = before.clone().unwrap_or_default();
    // an unchanged file is not written again: every write is a chance to lose another one
    if !stored.report(input, now) || before.as_ref() == Some(&stored) {
        return Ok(());
    }
    write_json(path, &stored)
}

/// Writes `value` in one rename, so a reader never sees half a file.
pub(crate) fn write_json(path: &Path, value: &impl Serialize) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut text = serde_json::to_string(value).map_err(std::io::Error::other)?;
    text.push('\n');
    // every session runs its own hook process: the name keeps them off each other's temp file
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The reading in words for the TUI header and `klobuk repo status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitsLine {
    /// `limits: 5-hour 42% (resets in 2 h 05 min) · weekly 17% (resets in 6 d 08 h) · read 40 s ago`,
    /// or that they are unknown and why.
    pub text: String,
    /// Ever shorter forms of `text` for narrow terminals: the weekly countdown goes first.
    pub shorter: Vec<String>,
    /// The age of the newest API response behind the reading (`40 s`); `None` without a reading.
    pub age: Option<String>,
    /// Who reported that newest response.
    pub source: Option<Source>,
}

impl LimitsLine {
    /// The fullest form that fits `width` columns, else the shortest.
    pub fn fit(&self, width: usize) -> &str {
        std::iter::once(&self.text)
            .chain(&self.shorter)
            .find(|line| line.chars().count() <= width)
            .or(self.shorter.last())
            .unwrap_or(&self.text)
    }
}

/// What `reading` says at `now` under `cfg`. Only the windows that count are named (see
/// [`Reading::counted`]); with none the limits are unknown, and a `failure` of the probe (why, when)
/// says what stands in the way.
pub fn limits_line(
    reading: Option<&Reading>,
    cfg: &LimitsCfg,
    now: i64,
    failure: Option<(String, i64)>,
) -> LimitsLine {
    let newest = reading.and_then(|r| {
        [r.five_hour, r.seven_day]
            .into_iter()
            .flatten()
            .max_by_key(|w| w.observed_at)
    });
    let age = newest.map(|w| fmt_age((now - w.observed_at).max(0)));
    let source = newest.map(|w| w.source);
    let probe_failed =
        failure.map(|(why, at)| format!("probe failed {} ago: {why}", fmt_age((now - at).max(0))));
    let known: Vec<_> = [WindowKind::FiveHour, WindowKind::Weekly]
        .into_iter()
        .filter_map(|kind| Some((kind, reading?.counted(kind, cfg, now)?)))
        .collect();
    // how much of its countdown each window keeps: 0 `(resets in X)`, 1 `(X)`, 2 nothing
    let form = |five: u8, week: u8| {
        let windows: Vec<String> = known
            .iter()
            .map(|(kind, w)| {
                let used = format!("{} {:.0}%", kind.label(), w.used_percentage);
                let left = countdown(w.resets_at - now);
                match if *kind == WindowKind::FiveHour { five } else { week } {
                    0 => format!("{used} (resets in {left})"),
                    1 => format!("{used} ({left})"),
                    _ => used,
                }
            })
            .collect();
        let age = age.as_deref().unwrap_or_default();
        let by = source.map(Source::label).unwrap_or_default();
        format!("limits: {} · read {age} ago ({by})", windows.join(" · "))
    };
    let unknown = |why: String| {
        let short = probe_failed
            .as_ref()
            .map(|_| "limits: unknown (probe failed)".to_string());
        (format!("limits: unknown ({why})"), Vec::from_iter(short))
    };
    let (text, shorter) = match (&age, known.is_empty()) {
        (None, _) => unknown(probe_failed.clone().unwrap_or_else(|| "no reading".to_string())),
        (Some(age), true) => unknown(match &probe_failed {
            Some(failed) => format!("last reading {age} old; {failed}"),
            None => format!("last reading {age} old"),
        }),
        (Some(_), false) => {
            let mut shorter = vec![form(0, 1), form(0, 2), form(1, 2), form(2, 2)];
            let text = form(0, 0);
            shorter.dedup();
            shorter.retain(|s| *s != text);
            (text, shorter)
        }
    };
    LimitsLine {
        text,
        shorter,
        age,
        source,
    }
}

/// Now, in the local offset of this machine (UTC when it cannot be read): for the times people see.
pub fn local_now() -> OffsetDateTime {
    OffsetDateTime::now_utc().to_offset(UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC))
}

// ---- the private file ----

/// Environment variable that replaces the location of the private file. The tests use only this.
pub const ENV_PRIVATE_FILE: &str = "KLOBUK_PRIVATE_FILE";
/// Name of the private file inside the configuration directory (`<config dir>/klobuk/`).
pub const PRIVATE_FILE: &str = "private.toml";
/// Shortest account name that is watched without being listed: a shorter one would hit ordinary words.
pub const MIN_ACCOUNT_NAME: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Os {
    Windows,
    Mac,
    Other,
}

impl Os {
    fn current() -> Os {
        if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::Mac
        } else {
            Os::Other
        }
    }
}

/// An environment lookup: the name of a variable to its value, `None` when unset or empty.
type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

fn process_env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

/// The user's configuration directory for klobuk, from the environment alone (no dependency):
/// `%APPDATA%\klobuk`, `~/Library/Application Support/klobuk`, `$XDG_CONFIG_HOME/klobuk` or
/// `~/.config/klobuk`. `None` when the variables it needs are not set.
fn config_dir(os: Os, env: Env) -> Option<PathBuf> {
    let dir = match os {
        Os::Windows => PathBuf::from(env("APPDATA")?),
        Os::Mac => PathBuf::from(env("HOME")?)
            .join("Library")
            .join("Application Support"),
        // the XDG spec ignores a relative `XDG_CONFIG_HOME`
        Os::Other => match env("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            Some(xdg) => xdg,
            None => PathBuf::from(env("HOME")?).join(".config"),
        },
    };
    Some(dir.join("klobuk"))
}

/// Where the private file is looked for: `KLOBUK_PRIVATE_FILE` when set, else the configuration directory.
fn private_path(os: Os, env: Env) -> Option<PathBuf> {
    match env(ENV_PRIVATE_FILE) {
        Some(p) => Some(PathBuf::from(p)),
        None => config_dir(os, env).map(|d| d.join(PRIVATE_FILE)),
    }
}

/// The account names of the current user, from the environment, that are long enough to be watched.
fn account_names(env: Env) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for var in ["USERNAME", "USER", "LOGNAME"] {
        let Some(v) = env(var) else { continue };
        let name = v.to_string_lossy().trim().to_string();
        if name.chars().count() >= MIN_ACCOUNT_NAME && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// The file's shape. An unknown key is an error: a typo (`wacth = [...]`) must not switch a list off silently.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct PrivateToml {
    #[serde(default)]
    watch: Vec<String>,
    #[serde(default)]
    allow_emails: Vec<String>,
}

/// Parses the file. The error names the line and never quotes the file: the toml message can repeat
/// a value (`invalid type: string "anna"`), and the entries are private.
fn parse_private(raw: &str) -> Result<PrivateToml, String> {
    let text = raw.trim_start_matches('\u{feff}');
    toml::from_str(text).map_err(|e| {
        let line = e.span().map(|s| {
            let upto = &text.as_bytes()[..s.start.min(text.len())];
            upto.iter().filter(|b| **b == b'\n').count() + 1
        });
        match line {
            Some(n) => format!("line {n} is not valid"),
            None => "the file is not valid".to_string(),
        }
    })
}

fn clean(list: Vec<String>) -> Vec<String> {
    list.into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// What the owner keeps private: the optional file (outside any repository, one for all projects) and
/// the account name. `klobuk-core` gets the lists as arguments and reads neither.
#[derive(Debug, Default)]
pub struct Private {
    /// Where the file is looked for; `None` when no variable names a location.
    pub path: Option<PathBuf>,
    /// Whether the file exists. A missing file is not an error and changes nothing.
    pub present: bool,
    /// The `watch` list of the file.
    pub file_words: Vec<String>,
    /// The `allow_emails` list of the file.
    pub allowed_emails: Vec<String>,
    /// Account names of the current user that are watched without being listed.
    pub account: Vec<String>,
}

impl Private {
    /// Reads the file the environment points at. Fails on a file that exists but cannot be read or
    /// parsed: a list that was meant to hide something must not be dropped without a word.
    pub fn load() -> Result<Private, AppError> {
        Private::load_with(Os::current(), &process_env)
    }

    fn load_with(os: Os, env: Env) -> Result<Private, AppError> {
        let path = private_path(os, env);
        let mut me = Private {
            account: account_names(env),
            path: path.clone(),
            ..Private::default()
        };
        let Some(path) = path else { return Ok(me) };
        let raw = match std::fs::read(&path) {
            Ok(bytes) => String::from_utf8(bytes)
                .map_err(|_| AppError::validation(format!("{}: the file is not UTF-8", path.display())))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(me),
            Err(e) => return Err(AppError::io(format!("{}: {e}", path.display()))),
        };
        let parsed =
            parse_private(&raw).map_err(|why| AppError::validation(format!("{}: {why}", path.display())))?;
        me.present = true;
        me.file_words = clean(parsed.watch);
        me.allowed_emails = clean(parsed.allow_emails);
        Ok(me)
    }

    /// The words to redact: the listed ones, then the account name.
    pub fn words(&self) -> Vec<&str> {
        self.file_words
            .iter()
            .chain(&self.account)
            .map(String::as_str)
            .collect()
    }

    pub fn allowed(&self) -> Vec<&str> {
        self.allowed_emails.iter().map(String::as_str).collect()
    }

    /// The path of the file with forward slashes, as the other commands print paths.
    pub fn display_path(&self) -> Option<String> {
        self.path.as_ref().map(|p| p.to_string_lossy().replace('\\', "/"))
    }

    /// A warning when the file exists and lies inside a git work tree: a private list kept there can
    /// be committed by accident.
    pub fn repository_warning(&self) -> Option<String> {
        if !self.present {
            return None;
        }
        let dir = self.path.as_deref()?.parent()?;
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        git::common_dir(dir).ok()?;
        Some(format!(
            "the private file {} lies inside a git work tree; a private list must not be kept in a repository, move it out",
            self.display_path()?
        ))
    }
}

/// The running klobuk binary as a forward-slash path (what workers and hooks call).
pub fn klobuk_bin() -> String {
    std::env::current_exe()
        .map(|p| {
            let s = p.to_string_lossy().replace('\\', "/");
            s.strip_prefix("//?/").map(str::to_string).unwrap_or(s)
        })
        .unwrap_or_else(|_| "klobuk".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use klobuk_core::limits::Source;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Fx {
        _dir: tempfile::TempDir,
        ctx: Ctx,
        cfg: PathBuf,
    }

    /// A context over a temp repo whose `.factory/config.toml` holds the default config.
    fn fixture() -> Fx {
        let dir = tempfile::Builder::new().prefix("klobuk-ctx-").tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let factory = root.join(FACTORY_DIR);
        std::fs::create_dir_all(&factory).unwrap();
        let cfg = factory.join(CONFIG_FILE);
        std::fs::write(&cfg, Config::default_toml()).unwrap();
        let ctx = Ctx {
            root,
            config: Config::default(),
            store: SqliteStore::open(&factory.join(DB_FILE)).unwrap(),
            lane: klobuk_core::LANE_ORCHESTRATOR.into(),
            limits_file: None,
        };
        Fx { _dir: dir, ctx, cfg }
    }

    fn with_parallel(n: usize) -> String {
        let text = Config::default_toml().replace("max_parallel = 3", &format!("max_parallel = {n}"));
        assert_ne!(
            text,
            Config::default_toml(),
            "the default max_parallel is no longer 3"
        );
        text
    }

    #[test]
    fn an_unchanged_file_is_not_applied_again() {
        let mut fx = fixture();
        let mut watch = ConfigWatch::new(&fx.ctx);
        fx.ctx.config.scheduler.max_parallel = 9; // a re-parse would overwrite this
        assert_eq!(watch.refresh(&mut fx.ctx), None);
        assert_eq!(fx.ctx.config.scheduler.max_parallel, 9);
    }

    #[test]
    fn an_edited_valid_file_replaces_the_config() {
        let mut fx = fixture();
        let mut watch = ConfigWatch::new(&fx.ctx);
        std::fs::write(&fx.cfg, with_parallel(7)).unwrap();
        assert_eq!(watch.refresh(&mut fx.ctx), None);
        assert_eq!(fx.ctx.config.scheduler.max_parallel, 7);
    }

    #[test]
    fn a_bom_in_front_of_the_toml_is_ignored() {
        let mut fx = fixture();
        let mut watch = ConfigWatch::new(&fx.ctx);
        std::fs::write(&fx.cfg, format!("\u{feff}{}", with_parallel(5))).unwrap();
        assert_eq!(watch.refresh(&mut fx.ctx), None);
        assert_eq!(fx.ctx.config.scheduler.max_parallel, 5);
    }

    #[test]
    fn an_invalid_file_keeps_the_old_config_and_warns_once_per_content() {
        let mut fx = fixture();
        let mut watch = ConfigWatch::new(&fx.ctx);
        std::fs::write(&fx.cfg, with_parallel(7)).unwrap();
        assert_eq!(watch.refresh(&mut fx.ctx), None);

        // does not parse
        std::fs::write(&fx.cfg, "[scheduler]\nmax_parallel = \"many\"\n").unwrap();
        let warning = watch
            .refresh(&mut fx.ctx)
            .expect("first sight of broken content warns");
        assert!(warning.contains("keeping the previous config"), "{warning}");
        assert_eq!(fx.ctx.config.scheduler.max_parallel, 7, "old config stays");
        assert_eq!(
            watch.refresh(&mut fx.ctx),
            None,
            "same content: no second warning"
        );
        assert_eq!(watch.refresh(&mut fx.ctx), None);

        // parses but fails validation: different content, so it warns again
        std::fs::write(&fx.cfg, with_parallel(0)).unwrap();
        let warning = watch.refresh(&mut fx.ctx).expect("new broken content warns");
        assert!(warning.contains("max_parallel"), "{warning}");
        assert_eq!(fx.ctx.config.scheduler.max_parallel, 7);
        assert_eq!(watch.refresh(&mut fx.ctx), None);

        // restoring the content the context already runs with clears the warning state, and a
        // later edit is applied
        std::fs::write(&fx.cfg, with_parallel(7)).unwrap();
        assert_eq!(watch.refresh(&mut fx.ctx), None);
        std::fs::write(&fx.cfg, with_parallel(2)).unwrap();
        assert_eq!(watch.refresh(&mut fx.ctx), None);
        assert_eq!(fx.ctx.config.scheduler.max_parallel, 2);
    }

    // ---- the private file: every test feeds an invented environment, never the real one ----

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, v)| *n == k && !v.is_empty())
                .map(|(_, v)| OsString::from(*v))
        }
    }

    #[test]
    fn the_configuration_directory_follows_the_system() {
        // `XDG_CONFIG_HOME` counts only when absolute, and `/ex/xdg` is not on Windows (no drive)
        const XDG: &str = if cfg!(windows) { r"C:\ex\xdg" } else { "/ex/xdg" };
        let env = env_of(&[
            ("APPDATA", "/ex/roaming"),
            ("HOME", "/ex/home"),
            ("XDG_CONFIG_HOME", XDG),
        ]);
        let want = |p: &str| Some(PathBuf::from(p));
        assert_eq!(
            config_dir(Os::Windows, &env),
            want("/ex/roaming").map(|p| p.join("klobuk"))
        );
        assert_eq!(
            config_dir(Os::Mac, &env),
            want("/ex/home").map(|p| p.join("Library").join("Application Support").join("klobuk"))
        );
        assert_eq!(config_dir(Os::Other, &env), want(XDG).map(|p| p.join("klobuk")));
    }

    #[test]
    fn xdg_falls_back_to_dot_config_and_ignores_a_relative_value() {
        let home_only = env_of(&[("HOME", "/ex/home")]);
        let dot_config = PathBuf::from("/ex/home").join(".config").join("klobuk");
        assert_eq!(config_dir(Os::Other, &home_only), Some(dot_config.clone()));
        let relative = env_of(&[("HOME", "/ex/home"), ("XDG_CONFIG_HOME", "rel/dir")]);
        assert_eq!(config_dir(Os::Other, &relative), Some(dot_config));
        let blank = env_of(&[("HOME", "/ex/home"), ("XDG_CONFIG_HOME", "")]);
        assert!(config_dir(Os::Other, &blank).is_some());
    }

    #[test]
    fn without_the_variables_there_is_no_directory_and_no_file() {
        let none = env_of(&[]);
        for os in [Os::Windows, Os::Mac, Os::Other] {
            assert_eq!(config_dir(os, &none), None);
            assert_eq!(private_path(os, &none), None);
        }
        let loaded = Private::load_with(Os::Windows, &none).unwrap();
        assert!(!loaded.present && loaded.path.is_none());
    }

    #[test]
    fn the_override_variable_wins_over_the_directory() {
        let env = env_of(&[
            ("APPDATA", "/ex/roaming"),
            (ENV_PRIVATE_FILE, "/ex/elsewhere/mine.toml"),
        ]);
        assert_eq!(
            private_path(Os::Windows, &env),
            Some(PathBuf::from("/ex/elsewhere/mine.toml"))
        );
        let plain = env_of(&[("APPDATA", "/ex/roaming")]);
        assert_eq!(
            private_path(Os::Windows, &plain),
            Some(PathBuf::from("/ex/roaming").join("klobuk").join(PRIVATE_FILE))
        );
    }

    #[test]
    fn the_usage_reading_lives_next_to_the_private_file() {
        let plain = env_of(&[("APPDATA", "/ex/roaming")]);
        assert_eq!(
            limits_path_with(Os::Windows, &plain),
            Some(PathBuf::from("/ex/roaming").join("klobuk").join(LIMITS_FILE))
        );
        let moved = env_of(&[(ENV_PRIVATE_FILE, "/ex/elsewhere/mine.toml")]);
        assert_eq!(
            limits_path_with(Os::Windows, &moved),
            Some(PathBuf::from("/ex/elsewhere").join(LIMITS_FILE))
        );
        assert_eq!(limits_path_with(Os::Windows, &env_of(&[])), None);
    }

    #[test]
    fn the_reading_is_put_into_words_with_its_age_or_called_unknown() {
        let cfg = LimitsCfg::default();
        let reading = |observed_at| Reading {
            five_hour: Some(klobuk_core::limits::Window {
                used_percentage: 42.4,
                resets_at: 100_000,
                observed_at,
                source: Source::Session,
            }),
            seven_day: None,
        };
        let text = |r: Option<&Reading>| limits_line(r, &cfg, 10_000, None).text;
        assert_eq!(text(None), "limits: unknown (no reading)");
        assert_eq!(
            text(Some(&reading(9_701))),
            "limits: 5-hour 42% (resets in 1 d 01 h) · read 4 min ago (session)"
        );
        assert_eq!(
            text(Some(&reading(9_699))),
            "limits: unknown (last reading 5 min old)"
        );
        assert_eq!(
            limits_line(Some(&reading(9_960)), &cfg, 10_000, None)
                .age
                .as_deref(),
            Some("40 s")
        );
    }

    #[test]
    fn each_window_has_a_countdown_and_the_weekly_one_is_shortened_first() {
        let now = 1_000_000;
        let window = |used_percentage, resets_in| {
            Some(klobuk_core::limits::Window {
                used_percentage,
                resets_at: now + resets_in,
                observed_at: now - 40,
                source: Source::Session,
            })
        };
        let reading = Reading {
            five_hour: window(69.0, 2 * 3_600 + 5 * 60),
            seven_day: window(30.0, 6 * 86_400 + 8 * 3_600),
        };
        let line = limits_line(Some(&reading), &LimitsCfg::default(), now, None);
        let forms: Vec<&str> = std::iter::once(&line.text)
            .chain(&line.shorter)
            .map(String::as_str)
            .collect();
        assert_eq!(
            forms,
            [
                "limits: 5-hour 69% (resets in 2 h 05 min) · weekly 30% (resets in 6 d 08 h) · read 40 s ago (session)",
                "limits: 5-hour 69% (resets in 2 h 05 min) · weekly 30% (6 d 08 h) · read 40 s ago (session)",
                "limits: 5-hour 69% (resets in 2 h 05 min) · weekly 30% · read 40 s ago (session)",
                "limits: 5-hour 69% (2 h 05 min) · weekly 30% · read 40 s ago (session)",
                "limits: 5-hour 69% · weekly 30% · read 40 s ago (session)",
            ]
        );
        assert_eq!(line.fit(200), forms[0]);
        assert_eq!(line.fit(81), forms[2]);
        assert_eq!(line.fit(10), forms[4], "nothing fits: the shortest");
        // a countdown of minutes
        let soon = Reading {
            five_hour: window(69.0, 12 * 60),
            seven_day: None,
        };
        assert_eq!(
            limits_line(Some(&soon), &LimitsCfg::default(), now, None).text,
            "limits: 5-hour 69% (resets in 12 min) · read 40 s ago (session)"
        );
    }

    #[test]
    fn a_failed_probe_is_said_where_the_limits_are_unknown() {
        let cfg = LimitsCfg::default();
        let failure = Some(("no answer within 60 s".to_string(), 9_880));
        let line = limits_line(None, &cfg, 10_000, failure.clone());
        assert_eq!(
            line.text,
            "limits: unknown (probe failed 2 min ago: no answer within 60 s)"
        );
        assert_eq!(line.fit(40), "limits: unknown (probe failed)");
        let reading = |observed_at| Reading {
            five_hour: Some(klobuk_core::limits::Window {
                used_percentage: 42.0,
                resets_at: 100_000,
                observed_at,
                source: Source::Probe,
            }),
            seven_day: None,
        };
        assert_eq!(
            limits_line(Some(&reading(9_000)), &cfg, 10_000, failure.clone()).text,
            "limits: unknown (last reading 16 min old; probe failed 2 min ago: no answer within 60 s)"
        );
        // a reading that counts says more than an earlier failure
        assert_eq!(
            limits_line(Some(&reading(9_960)), &cfg, 10_000, failure).text,
            "limits: 5-hour 42% (resets in 1 d 01 h) · read 40 s ago (probe)"
        );
    }

    #[test]
    fn the_probe_is_asked_only_before_acting_and_only_without_a_reading() {
        let fx = fixture();
        let mut ctx = fx.ctx;
        let path = ctx.root.join("usage.json");
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        let probe = Probe::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            let soon = OffsetDateTime::now_utc() + time::Duration::hours(2);
            let month = soon.month().to_string();
            let reset = format!("{} {}, {}", &month[..3], soon.day(), clock_12h(soon));
            let result = format!(
                "Current session: 95% used · resets {reset} (UTC)\n\
                 Current week (all models): 10% used · resets {reset} (UTC)"
            );
            Ok(serde_json::json!({ "is_error": false, "num_turns": 0, "result": result }).to_string())
        });
        ctx.limits_file = Some(LimitsFile {
            path: path.clone(),
            probe: Some(probe),
        });
        // reporting never asks
        assert_eq!(ctx.brake(), Brake::NoReading);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        // about to start a session: asked, and the answer holds it back
        assert!(!ctx.may_start_session().unwrap());
        assert_eq!(ctx.pause().map(|p| p.used_percentage), Some(95.0));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // a session reports: not asked
        std::fs::remove_file(ctx.root.join("limits-probe.json")).unwrap();
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let window = format!(
            r#"{{"used_percentage":10,"resets_at":{},"observed_at":{now}}}"#,
            now + 600
        );
        std::fs::write(&path, format!(r#"{{"five_hour":{window},"seven_day":{window}}}"#)).unwrap();
        assert!(ctx.may_start_session().unwrap());
        assert!(ctx.pause().is_none());
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    fn clock_12h(t: OffsetDateTime) -> String {
        let hour = match t.hour() % 12 {
            0 => 12,
            h => h,
        };
        let half = if t.hour() < 12 { "am" } else { "pm" };
        format!("{hour}:{:02}{half}", t.minute())
    }

    #[test]
    fn with_after_reset_wait_a_pause_is_held_until_it_is_released() {
        let fx = fixture();
        let mut ctx = fx.ctx;
        let path = ctx.root.join("usage.json");
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let write = |used: f64, resets_at: i64| {
            let text = format!(
                r#"{{"five_hour":{{"used_percentage":{used},"resets_at":{resets_at},"observed_at":{now}}}}}"#
            );
            std::fs::write(&path, text).unwrap();
        };
        ctx.limits_file = Some(LimitsFile {
            path: path.clone(),
            probe: None,
        });
        let held = |ctx: &Ctx| ctx.pause().map(|p| (p.used_percentage, p.until_resumed));

        // the default: the reset ends the pause
        write(95.0, now + 600);
        assert_eq!(held(&ctx), Some((95.0, false)));
        write(10.0, now + 20_000);
        assert_eq!(held(&ctx), None);

        ctx.config.limits.after_reset = AfterReset::Wait;
        write(95.0, now + 600);
        assert_eq!(held(&ctx), Some((95.0, true)));
        write(10.0, now + 20_000);
        assert_eq!(held(&ctx), Some((95.0, true)), "the reset does not end it");
        assert!(!ctx.may_start_session().unwrap());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(held(&ctx), Some((95.0, true)), "nor does a missing reading");
        ctx.release_hold();
        assert_eq!(held(&ctx), None);

        // switching back to `resume` forgets a held pause for good
        write(95.0, now + 600);
        assert_eq!(held(&ctx), Some((95.0, true)));
        write(10.0, now + 20_000);
        ctx.config.limits.after_reset = AfterReset::Resume;
        assert_eq!(held(&ctx), None);
        ctx.config.limits.after_reset = AfterReset::Wait;
        assert_eq!(held(&ctx), None);

        // both reserves 0: the brake is off, whatever was held
        write(95.0, now + 600);
        assert!(held(&ctx).is_some());
        ctx.config.limits.five_hour_reserve_pct = 0;
        ctx.config.limits.weekly_reserve_pct = 0;
        assert_eq!(held(&ctx), None);
    }

    #[test]
    fn a_missing_or_broken_reading_is_no_reading() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LIMITS_FILE);
        assert_eq!(read_limits(&path), None);
        for broken in ["", "{ not json", "[1]", "{\"five_hour\": 5}"] {
            std::fs::write(&path, broken).unwrap();
            assert_eq!(read_limits(&path), None, "{broken:?}");
        }
        let fx = fixture();
        let mut ctx = fx.ctx;
        assert_eq!(ctx.brake(), Brake::Open, "no file set: no brake");
        ctx.limits_file = Some(LimitsFile {
            path: path.clone(),
            probe: None,
        });
        assert_eq!(ctx.brake(), Brake::NoReading, "a broken file");
        assert!(ctx.may_start_session().unwrap(), "nothing runs: one may start");
    }

    #[test]
    fn the_account_name_is_watched_from_three_characters_up() {
        let names = |env: &dyn Fn(&str) -> Option<OsString>| account_names(env);
        assert_eq!(names(&env_of(&[("USERNAME", "kim")])), ["kim"]);
        assert!(names(&env_of(&[("USERNAME", "jo"), ("USER", " ab ")])).is_empty());
        assert!(names(&env_of(&[("USERNAME", "   ")])).is_empty());
        assert!(names(&env_of(&[])).is_empty());
        // both variables, the same name once; three letters of a non-ASCII name count as three
        assert_eq!(
            names(&env_of(&[
                ("USERNAME", "zoë"),
                ("USER", "zoë"),
                ("LOGNAME", "bo")
            ])),
            ["zoë"]
        );
        assert_eq!(
            names(&env_of(&[("USERNAME", "ann"), ("USER", "bob")])),
            ["ann", "bob"]
        );
    }

    fn load_text(text: &str) -> (tempfile::TempDir, Result<Private, AppError>) {
        let dir = tempfile::Builder::new()
            .prefix("klobuk-private-")
            .tempdir()
            .unwrap();
        let file = dir.path().join("p.toml");
        std::fs::write(&file, text).unwrap();
        let path = file.to_string_lossy().into_owned();
        let env = move |k: &str| (k == ENV_PRIVATE_FILE).then(|| OsString::from(path.clone()));
        let loaded = Private::load_with(Os::Other, &env);
        (dir, loaded)
    }

    #[test]
    fn a_file_gives_two_lists_with_blank_entries_dropped() {
        let (_dir, loaded) = load_text(
            "watch = [\"anna\", \"  \", \" kowalczyk \"]\nallow_emails = [\"me@corp.example\", \"corp.example\"]\n",
        );
        let p = loaded.unwrap();
        assert!(p.present);
        assert_eq!(p.file_words, ["anna", "kowalczyk"]);
        assert_eq!(p.allowed_emails, ["me@corp.example", "corp.example"]);
    }

    #[test]
    fn either_list_may_be_missing_and_a_bom_is_ignored() {
        let (_d, loaded) = load_text("\u{feff}watch = [\"anna\"]\n");
        let p = loaded.unwrap();
        assert_eq!((p.file_words.len(), p.allowed_emails.len()), (1, 0));
        let (_d, loaded) = load_text("");
        let p = loaded.unwrap();
        assert!(p.present && p.file_words.is_empty() && p.allowed_emails.is_empty());
    }

    #[test]
    fn a_missing_file_is_not_an_error_and_holds_nothing() {
        let dir = tempfile::Builder::new()
            .prefix("klobuk-private-")
            .tempdir()
            .unwrap();
        let path = dir.path().join("absent.toml").to_string_lossy().into_owned();
        let env = move |k: &str| (k == ENV_PRIVATE_FILE).then(|| OsString::from(path.clone()));
        let p = Private::load_with(Os::Other, &env).unwrap();
        assert!(!p.present && p.file_words.is_empty() && p.allowed_emails.is_empty());
        assert!(p.path.is_some());
        assert_eq!(p.repository_warning(), None, "no file, nothing to warn about");
    }

    /// The error names the line and nothing from the file, whatever toml says about the value.
    #[test]
    fn a_bad_file_fails_with_a_line_number_and_never_quotes_an_entry() {
        for text in [
            "watch = \"hunter\"\n",
            "allow_emails = [\"ok@corp.example\"]\nwatch = [hunter\n",
            "wacth = [\"hunter\"]\n",
            "watch = [1, \"hunter\"]\n",
            "watch = [\"hunter\"\n",
        ] {
            let (_d, loaded) = load_text(text);
            let msg = loaded.unwrap_err().to_string();
            assert!(
                !msg.contains("hunter") && !msg.contains("ok@corp"),
                "{text:?}: {msg}"
            );
            assert!(msg.contains("p.toml") && msg.contains("not valid"), "{msg}");
        }
        let (_d, loaded) = load_text("allow_emails = []\nwatch = [hunter\n");
        assert!(loaded.unwrap_err().to_string().contains("line 2"));
    }

    #[test]
    fn a_path_that_cannot_be_read_is_an_error_not_an_empty_list() {
        let dir = tempfile::Builder::new()
            .prefix("klobuk-private-")
            .tempdir()
            .unwrap();
        let path = dir.path().to_string_lossy().into_owned(); // a directory
        let env = move |k: &str| (k == ENV_PRIVATE_FILE).then(|| OsString::from(path.clone()));
        assert!(Private::load_with(Os::Other, &env).is_err());
    }

    #[test]
    fn words_are_the_listed_ones_then_the_account_name() {
        let p = Private {
            file_words: vec!["anna".into()],
            account: vec!["kim".into()],
            allowed_emails: vec!["a@b.example".into()],
            ..Private::default()
        };
        assert_eq!(p.words(), ["anna", "kim"]);
        assert_eq!(p.allowed(), ["a@b.example"]);
    }

    #[test]
    fn a_vanished_file_keeps_the_old_config_and_warns_once() {
        let mut fx = fixture();
        let mut watch = ConfigWatch::new(&fx.ctx);
        std::fs::write(&fx.cfg, with_parallel(6)).unwrap();
        assert_eq!(watch.refresh(&mut fx.ctx), None);
        std::fs::remove_file(&fx.cfg).unwrap();
        let warning = watch.refresh(&mut fx.ctx).expect("a missing file warns");
        assert!(warning.contains("keeping the previous config"), "{warning}");
        assert_eq!(fx.ctx.config.scheduler.max_parallel, 6);
        assert_eq!(watch.refresh(&mut fx.ctx), None);
        std::fs::write(&fx.cfg, with_parallel(4)).unwrap();
        assert_eq!(watch.refresh(&mut fx.ctx), None);
        assert_eq!(fx.ctx.config.scheduler.max_parallel, 4);
    }
}
