//! `klobuk repo doctor` — environment and store health.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use klobuk_core::config::{GateCfg, GateWhen};
use klobuk_core::{IssueFilter, IssueStore};
use klobuk_store::serve_pulse;
use klobuk_vcs::gates::gate_program;
use serde::Serialize;

use super::lane;
use super::repo::{uncommitted, Uncommitted, IGNORE_LINES};
use crate::cli::Cli;
use crate::ctx::{Ctx, Private, CONFIG_FILE, FACTORY_DIR};
use crate::git;
use crate::output::{AppError, Rendered};
use crate::telemetry::otlp::{last_sent, process_env, sessions, Targets};
use crate::update_check;

#[derive(Serialize)]
struct Check {
    name: &'static str,
    ok: bool,
    required: bool,
    detail: String,
}

#[derive(Serialize)]
struct Report {
    ok: bool,
    checks: Vec<Check>,
}

fn version_of(bin: &str, args: &[&str]) -> Option<String> {
    let out = klobuk_core::otel::withhold_keys(&mut Command::new(bin))
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    Some(s.lines().next().unwrap_or("").trim().to_string())
}

fn tool(name: &'static str, bin: &str, args: &[&str], required: bool) -> Check {
    match version_of(bin, args) {
        Some(v) => Check {
            name,
            ok: true,
            required,
            detail: v,
        },
        None => Check {
            name,
            ok: false,
            required,
            detail: format!("{bin} not found on PATH"),
        },
    }
}

/// Env var that replaces the `gh` binary the github check runs (tests point it at a stand-in).
const GH_BIN_ENV: &str = "KLOBUK_GH_BIN";

/// First non-empty line of a command's output, stdout before stderr (older `gh` printed to stderr).
fn first_line(out: &std::process::Output) -> String {
    [&out.stdout, &out.stderr]
        .iter()
        .flat_map(|b| {
            String::from_utf8_lossy(b)
                .lines()
                .map(str::trim)
                .map(String::from)
                .collect::<Vec<_>>()
        })
        .find(|l| !l.is_empty())
        .unwrap_or_default()
}

/// `[merge] target = "github"` needs an authenticated `gh` and a resolvable remote; with the
/// `local` target the check is only informational (`required: false`) and runs nothing.
fn github_check(ctx: &Ctx) -> Check {
    if ctx.config.merge.target != "github" {
        return Check {
            name: "github",
            ok: false,
            required: false,
            detail: format!("skipped: [merge] target is {}", ctx.config.merge.target),
        };
    }
    let gh_bin = std::env::var(GH_BIN_ENV).unwrap_or_else(|_| "gh".into());
    let remote = &ctx.config.merge.github.remote;
    let auth = match klobuk_core::otel::withhold_keys(&mut Command::new(&gh_bin))
        .args(["auth", "status"])
        .output()
    {
        Ok(out) if out.status.success() => Ok(first_line(&out)),
        Ok(out) => {
            let line = first_line(&out);
            Err(format!(
                "`{gh_bin} auth status` failed ({}){}",
                out.status,
                if line.is_empty() {
                    String::new()
                } else {
                    format!(": {line}")
                }
            ))
        }
        Err(_) => Err(format!("{gh_bin} not found on PATH")),
    };
    let url = match klobuk_core::otel::withhold_keys(&mut Command::new("git"))
        .args(["remote", "get-url", remote])
        .current_dir(&ctx.root)
        .output()
    {
        Ok(out) if out.status.success() => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        Ok(out) => {
            let line = first_line(&out);
            Err(format!("`git remote get-url {remote}` failed: {line}"))
        }
        Err(e) => Err(format!("git remote get-url {remote}: {e}")),
    };
    let ok = auth.is_ok() && url.is_ok();
    let part = |label: &str, r: Result<String, String>| match r {
        Ok(v) => format!("{label}: {v}"),
        Err(e) => e,
    };
    Check {
        name: "github",
        ok,
        required: true,
        detail: format!("{}; {}", part("gh", auth), part(remote, url)),
    }
}

/// Every `IGNORE_LINES` entry must be ignored through `.gitignore` or `.git/info/exclude` (either
/// one is enough, as the lines are effective from both). Advisory only: a gap is a `warn`
/// (`required: false`), never a failure, because the repository still works without the lines.
fn gitignore_check(ctx: &Ctx) -> Check {
    let sources = [
        ctx.root.join(".gitignore"),
        git::common_dir(&ctx.root)
            .map(|d| d.join("info").join("exclude"))
            .unwrap_or_else(|_| ctx.root.join(".git").join("info").join("exclude")),
    ];
    // An unreadable or missing file counts as empty; if neither exists every line is missing.
    let contents: Vec<Option<String>> = sources.iter().map(|p| fs::read_to_string(p).ok()).collect();
    let present: HashSet<&str> = contents
        .iter()
        .flatten()
        .flat_map(|s| s.lines().map(str::trim))
        .collect();
    let missing: Vec<&str> = IGNORE_LINES
        .iter()
        .copied()
        .filter(|l| !present.contains(l))
        .collect();
    let detail = if missing.is_empty() {
        "all klobuk paths are ignored".to_string()
    } else {
        let none_exist = contents.iter().all(Option::is_none);
        format!(
            "{}missing: {}; run `klobuk repo init` to add them",
            if none_exist {
                "neither .gitignore nor .git/info/exclude exists; "
            } else {
                ""
            },
            missing.join(", ")
        )
    };
    Check {
        name: "gitignore",
        ok: missing.is_empty(),
        required: false,
        detail,
    }
}

/// Factory files git tracks (the config, the issue export) that differ from the last commit: a branch
/// that changes one of them is not merged, or not pulled. Advisory; the owner's other work is not doctor's
/// matter.
fn checkout_check(ctx: &Ctx) -> Check {
    let found = ctx
        .store
        .list_issues(&IssueFilter::default())
        .map_err(AppError::from)
        .and_then(|issues| uncommitted(&ctx.root, &ctx.config, &issues));
    let factory = |u: Uncommitted| {
        let prefix = format!("{FACTORY_DIR}/");
        u.only(|f| f.starts_with(&prefix))
    };
    let (ok, detail) = match found.map(|u| u.and_then(factory)) {
        Ok(None) => (true, "no uncommitted factory files".to_string()),
        // the continuation lines sit under the detail column
        Ok(Some(u)) => (false, u.message.replace('\n', "\n                ")),
        Err(e) => (false, format!("cannot check the main checkout: {}", e.message)),
    };
    Check {
        name: "checkout",
        ok,
        required: false,
        detail,
    }
}

/// The `.worktrees/` folders git does not list as a worktree (a `prunable` entry is not one either): what
/// a removal that could not finish leaves behind. Advisory (`required: false`).
fn worktrees_check(ctx: &Ctx) -> Check {
    let rel = ctx.config.repo.worktrees_dir.trim_end_matches('/');
    let check = |ok, detail| Check {
        name: "worktrees",
        ok,
        required: false,
        detail,
    };
    let listed = match klobuk_core::otel::withhold_keys(&mut Command::new("git"))
        .args(["worktree", "list", "--porcelain"])
        .current_dir(&ctx.root)
        .output()
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        Ok(out) => return check(false, format!("git worktree list failed: {}", first_line(&out))),
        Err(e) => return check(false, format!("git worktree list: {e}")),
    };
    // one record per worktree, separated by a blank line
    let known: HashSet<PathBuf> = listed
        .replace("\r\n", "\n")
        .split("\n\n")
        .filter(|record| !record.lines().any(|l| l.starts_with("prunable")))
        .filter_map(|record| record.lines().find_map(|l| l.strip_prefix("worktree ")))
        .filter_map(|path| fs::canonicalize(path).ok())
        .collect();
    let mut left: Vec<String> = fs::read_dir(ctx.root.join(rel))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter(|e| fs::canonicalize(e.path()).is_ok_and(|p| !known.contains(&p)))
        .map(|e| format!("{rel}/{}", e.file_name().to_string_lossy()))
        .collect();
    left.sort();
    // one klobuk was removing: say how far it got
    for r in lane::removals(ctx) {
        let target = lane::lane_rel(ctx, &r.id);
        for entry in left.iter_mut().filter(|l| **l == target) {
            let note = if r.gave_up {
                format!(
                    "klobuk gave up removing it: {}; close what uses it, then `klobuk lane clean {}`",
                    r.reason, r.id
                )
            } else {
                "klobuk tries again while `klobuk serve` runs".to_string()
            };
            *entry = format!("{target} ({note})");
        }
    }
    if left.is_empty() {
        return check(true, format!("no leftover folders in {rel}/"));
    }
    check(
        false,
        format!(
            "not a git worktree: {}; look inside, then delete the folder and run `git worktree prune`",
            left.join(", ")
        ),
    )
}

/// The private file of watched words and allowed e-mail addresses: its path and how many entries each
/// list holds, never an entry. Advisory (`required: false`): the export works without the file, but a
/// file that cannot be read stops it, and a file inside a git work tree can be committed by accident.
fn private_check() -> Check {
    let name = "private";
    let p = match Private::load() {
        Ok(p) => p,
        Err(e) => {
            return Check {
                name,
                ok: false,
                required: false,
                detail: format!("{}; the export refuses to run until this is fixed", e.message),
            }
        }
    };
    let account = if p.account.is_empty() {
        "account name not watched (not set, or shorter than 3 characters)"
    } else {
        "account name watched"
    };
    let Some(path) = p.display_path() else {
        return Check {
            name,
            ok: true,
            required: false,
            detail: format!(
                "no private file: no location is set (KLOBUK_PRIVATE_FILE, APPDATA, HOME); {account}"
            ),
        };
    };
    if !p.present {
        return Check {
            name,
            ok: true,
            required: false,
            detail: format!("no private file at {path} (optional); {account}"),
        };
    }
    let warning = p.repository_warning();
    Check {
        name,
        ok: warning.is_none(),
        required: false,
        detail: format!(
            "{path}: {} watched word(s), {} allowed e-mail entr(ies); {account}{}",
            p.file_words.len(),
            p.allowed_emails.len(),
            warning.map(|w| format!("; {w}")).unwrap_or_default()
        ),
    }
}

/// The state of the `klobuk serve` loop, worded like the TUI banner. Advisory (`required: false`): a repo
/// is healthy without a loop, it just does nothing on its own. Unlike the TUI this also looks the
/// pid up, so a loop killed a moment ago is reported at once.
fn loop_check(ctx: &Ctx) -> Check {
    let pulse = match serve_pulse::read(&ctx.root) {
        Ok(p) => p,
        Err(e) => {
            return Check {
                name: "loop",
                ok: false,
                required: false,
                detail: format!("the pulse is unreadable ({e}); the next `klobuk serve` replaces it"),
            }
        }
    };
    let alive = pulse
        .as_ref()
        .filter(|p| p.stopped_at.is_none())
        .and_then(|p| serve_pulse::pid_alive(p.pid));
    let state = serve_pulse::judge(pulse.as_ref(), time::OffsetDateTime::now_utc(), alive);
    let mode = pulse
        .as_ref()
        .map_or(serve_pulse::ServeMode::Dispatch, |p| p.mode);
    let detail = match (&state, &pulse) {
        (serve_pulse::LoopState::Running { age_s, .. }, Some(p)) => format!(
            "running ({}), pid {}, last tick {} ago, {} tick(s)",
            p.mode.as_str(),
            p.pid,
            serve_pulse::fmt_age(*age_s),
            p.ticks
        ),
        _ => state.banner(mode, None).unwrap_or_default(),
    };
    Check {
        name: "loop",
        ok: state.is_running(),
        required: false,
        detail,
    }
}

/// Whether `[serve] keep_awake` is on. Advisory (`required: false`) and never a warning: both values
/// are a choice.
fn keep_awake_check(ctx: &Ctx) -> Check {
    let on = ctx.config.serve.keep_awake;
    let detail = match (on, cfg!(windows)) {
        (true, true) => "on: the loop holds off sleep while agents, gates or reviews work, on AC power",
        (false, true) => {
            "off: Windows may sleep while agents work (`klobuk config set serve.keep_awake true`)"
        }
        (true, false) => "on, but it does nothing on this system: only Windows is supported",
        (false, false) => "off; it does nothing on this system: only Windows is supported",
    };
    Check {
        name: "keep_awake",
        ok: true,
        required: false,
        detail: detail.into(),
    }
}

/// The `[serve] min_battery_percent` in force. Advisory like `keep_awake`: every value is a choice.
fn min_battery_check(ctx: &Ctx) -> Check {
    let floor = ctx.config.serve.min_battery_percent;
    let mut detail = match floor {
        0 => "off (Windows only): the loop starts work at any battery level \
              (`klobuk config set serve.min_battery_percent 30`)"
            .to_string(),
        n => format!("{n}% (Windows only): on battery below it the loop starts no agent, gate or review"),
    };
    if !cfg!(windows) {
        detail.push_str("; it does nothing on this system: only Windows is supported");
    }
    Check {
        name: "min_battery",
        ok: true,
        required: false,
        detail,
    }
}

/// A newer release of klobuk, asked for here when the daily request is due. No row without one and
/// none with `[updates] check = false`; advisory (`required: false`).
fn update_row(ctx: &Ctx) -> Option<Check> {
    let enabled = ctx.config.updates.check;
    if let Some(source) = update_check::source().filter(|_| enabled) {
        source.refresh(update_check::DOCTOR_TIMEOUT);
    }
    Some(Check {
        name: "update",
        ok: false,
        required: false,
        detail: update_check::found(enabled)?.line(),
    })
}

/// Whether `program` starts from `root` the way the gate runner starts it: a path is taken from the
/// repository root, a bare name is looked up in `path`. Nothing is run. On Windows only `.exe` is
/// implied, so a `.cmd` or `.bat` script is found under its full name only.
fn program_exists(root: &Path, program: &str, path: &OsStr) -> bool {
    let mut names = vec![program.to_string()];
    if cfg!(windows) && Path::new(program).extension().is_none() {
        names = vec![format!("{program}.exe")];
    }
    let dirs: Vec<PathBuf> = if program.contains(['/', '\\']) {
        vec![root.to_path_buf()]
    } else {
        std::env::split_paths(path).collect()
    };
    dirs.iter()
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .any(|file| is_executable(&file))
}

#[cfg(unix)]
fn is_executable(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(file).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(file: &Path) -> bool {
    file.is_file()
}

/// The subcommands `cargo` knows in `root`: built in, installed `cargo-<name>` programs and aliases.
/// `None` when cargo cannot be asked.
fn cargo_commands(root: &Path) -> Option<HashSet<String>> {
    // the flag beats CARGO_TERM_COLOR=always, which wraps every name in ANSI codes
    let out = klobuk_core::otel::withhold_keys(&mut Command::new("cargo"))
        .args(["--color", "never", "--list"])
        .current_dir(root)
        .output()
        .ok()?;
    out.status.success().then(|| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.starts_with(' '))
            .filter_map(|l| l.split_whitespace().next())
            .map(str::to_string)
            .collect()
    })
}

/// The subcommand of a gate that starts `cargo` directly; `None` for another program, or when flags
/// come before the subcommand.
fn cargo_subcommand(gate: &GateCfg) -> Option<&str> {
    let (program, args) = gate.cmd.split_first()?;
    if gate.shell.is_some() || Path::new(program).file_stem()? != "cargo" {
        return None;
    }
    let first = args.iter().find(|a| !a.starts_with('+'))?;
    (!first.starts_with('-')).then_some(first.as_str())
}

fn cargo_install_hint(subcommand: &str) -> String {
    match subcommand {
        "clippy" => "run `rustup component add clippy`".into(),
        "fmt" => "run `rustup component add rustfmt`".into(),
        "nextest" => "run `cargo install cargo-nextest --locked`".into(),
        other => format!("run `cargo install cargo-{other}`"),
    }
}

/// How to get a missing program that is not a cargo subcommand. `script` is the full name of a
/// Windows script of that name, which the runner does not start without it.
fn program_install_hint(program: &str, script: Option<String>) -> String {
    if let Some(script) = script {
        return format!("`{script}` is there: name it so in `cmd`, or set `shell` for the gate");
    }
    if program == "cargo" {
        return "install Rust from https://rustup.rs".into();
    }
    if program.contains(['/', '\\']) {
        return "there is no such program file under the repository root".into();
    }
    "install it and put it on PATH".into()
}

/// Why `gate` cannot start, as `` `<program>` is not installed; <how to get it> ``.
fn gate_problem(
    root: &Path,
    gate: &GateCfg,
    path: &OsStr,
    cargo: &mut Option<Option<HashSet<String>>>,
) -> Option<String> {
    let program = gate_program(&gate.cmd, gate.shell.as_deref())?;
    if !program_exists(root, &program, path) {
        let script = ["cmd", "bat"]
            .iter()
            .map(|ext| format!("{program}.{ext}"))
            .find(|s| cfg!(windows) && program_exists(root, s, path));
        let hint = program_install_hint(&program, script);
        return Some(format!("`{program}` is not installed; {hint}"));
    }
    let subcommand = cargo_subcommand(gate)?;
    let known = cargo.get_or_insert_with(|| cargo_commands(root)).as_ref()?;
    (!known.contains(subcommand)).then(|| {
        format!(
            "`cargo-{subcommand}` is not installed; {}",
            cargo_install_hint(subcommand)
        )
    })
}

/// Every gate's program must be installed: a missing one fails the gate after the work is done.
/// Advisory (`required: false`): the gates may run on another machine than this shell.
fn gates_check(ctx: &Ctx) -> Check {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut cargo = None;
    let problems: Vec<String> = ctx
        .config
        .gates
        .iter()
        .filter_map(|g| {
            let problem = gate_problem(&ctx.root, g, &path, &mut cargo)?;
            Some(format!("gate `{}`: {problem}", g.name))
        })
        .collect();
    let detail = match (problems.is_empty(), ctx.config.gates.len()) {
        (true, 0) => "no gates configured".to_string(),
        (true, n) => format!("the programs of {n} gate(s) are installed"),
        // the continuation lines sit under the detail column
        (false, _) => problems.join("\n                "),
    };
    Check {
        name: "gates",
        ok: problems.is_empty(),
        required: false,
        detail,
    }
}

/// Gates with `paths`: a pattern no tracked file matches, and a gate that nothing is sure to run on the
/// whole repository, both leave a gate out without a word. No row without `paths`; advisory
/// (`required: false`).
fn gate_paths_check(ctx: &Ctx) -> Option<Check> {
    let gates: Vec<&GateCfg> = ctx.config.gates.iter().filter(|g| g.paths.is_some()).collect();
    if gates.is_empty() {
        return None;
    }
    let mut problems = Vec::new();
    match git::tracked_files(&ctx.root) {
        Ok(files) => {
            for gate in &gates {
                for pattern in gate.paths.iter().flatten() {
                    // the matcher that decides about a skip, asked about one pattern
                    let alone = GateCfg {
                        paths: Some(vec![pattern.clone()]),
                        ..GateCfg::default()
                    };
                    if alone.skip_reason(Some(&files)).is_some() {
                        problems.push(format!(
                            "gate `{}`: the pattern `{pattern}` matches no tracked file; correct it in \
                             `paths` in {FACTORY_DIR}/{CONFIG_FILE}, or add its files with `git add`",
                            gate.name
                        ));
                    }
                }
            }
        }
        Err(e) => problems.push(format!("cannot list the tracked files: {}", e.message)),
    }
    if !ctx.config.merge.verify_main_after {
        problems.push(
            "gates have `paths` and `merge.verify_main_after` is off, so no step runs all the gates \
             together; run `klobuk config set merge.verify_main_after true`"
                .to_string(),
        );
    }
    for gate in gates.iter().filter(|g| !g.runs_in(GateWhen::Main)) {
        problems.push(format!(
            "gate `{}`: add \"main\" to its `when`, or the run on main leaves it out",
            gate.name
        ));
    }
    Some(Check {
        name: "gate_paths",
        ok: problems.is_empty(),
        required: false,
        detail: if problems.is_empty() {
            "every pattern matches a file, and the gates with `paths` run on main".to_string()
        } else {
            // the continuation lines sit under the detail column
            problems.join("\n                ")
        },
    })
}

/// Whether telemetry is on, and where each kind goes with the variables of this shell. Only the host
/// of an address is shown: the address and the headers can hold a key.
fn telemetry_check(ctx: &Ctx) -> Check {
    let (ok, detail) = if ctx.config.telemetry.enabled {
        let (mut ok, mut detail) = telemetry_detail(&Targets::from_env(&process_env), last_sent(&ctx.root));
        if ctx.config.telemetry.workers {
            let (well, said) = sessions::check(&process_env);
            ok &= well;
            for line in said {
                detail.push_str(&format!("; {line}"));
            }
        }
        (ok, detail)
    } else {
        (true, "off ([telemetry] enabled = false)".to_string())
    };
    Check {
        name: "telemetry",
        ok,
        required: false,
        detail,
    }
}

fn telemetry_detail(targets: &Targets, last: [Option<String>; 3]) -> (bool, String) {
    let [logs, metrics, traces] = last;
    let mut sent = Vec::new();
    let mut off = Vec::new();
    for (kind, host, at) in [
        ("logs", &targets.logs, logs),
        ("metrics", &targets.metrics, metrics),
        ("traces", &targets.traces, traces),
    ] {
        match host {
            Some(host) => {
                let at = at.map_or_else(|| "nothing sent yet".to_string(), |t| format!("last sent {t}"));
                sent.push(format!("{kind} to {host} ({at})"));
            }
            // a kind with a problem is named by it below
            None if !targets.problems.iter().any(|p| p.starts_with(kind)) => off.push(kind),
            None => {}
        }
    }
    let mut detail = if sent.is_empty() {
        "on, but nothing is sent".to_string()
    } else {
        format!("on: {}", sent.join(", "))
    };
    if sent.is_empty() && targets.problems.is_empty() {
        detail.push_str(": no OTEL_EXPORTER_OTLP_* variable names an address for logs, metrics or traces");
    } else if !sent.is_empty() {
        for kind in off {
            detail.push_str(&format!("; {kind} are off"));
        }
    }
    for problem in &targets.problems {
        detail.push_str(&format!("; {problem}"));
    }
    (!sent.is_empty() && targets.problems.is_empty(), detail)
}

pub fn run(cli: &Cli) -> Result<Rendered, AppError> {
    let ctx = Ctx::load(cli)?;
    let mut checks = vec![tool("git", "git", &["--version"], true)];
    checks.push(Check {
        name: "repo_root",
        ok: true,
        required: true,
        detail: ctx.root.to_string_lossy().replace('\\', "/"),
    });
    checks.push(Check {
        name: "config",
        ok: true,
        required: true,
        detail: format!(
            "{FACTORY_DIR}/{CONFIG_FILE}: prefix {}, max_parallel {}",
            ctx.config.repo.prefix, ctx.config.scheduler.max_parallel
        ),
    });
    let db = match (ctx.store.schema_version(), ctx.store.repo()) {
        (Ok(v), Ok(repo)) => Check {
            name: "database",
            ok: v == klobuk_store::SCHEMA_VERSION,
            required: true,
            detail: format!(
                "schema {v}, prefix {}, next_seq {}",
                repo.id_prefix, repo.next_seq
            ),
        },
        (Err(e), _) | (_, Err(e)) => Check {
            name: "database",
            ok: false,
            required: true,
            detail: e.to_string(),
        },
    };
    checks.push(db);
    checks.push(tool("herdr", "herdr", &["--version"], false));
    checks.push(tool("claude", "claude", &["--version"], false));
    checks.push(gates_check(&ctx));
    checks.extend(gate_paths_check(&ctx));
    checks.push(github_check(&ctx));
    checks.push(gitignore_check(&ctx));
    checks.push(checkout_check(&ctx));
    checks.push(worktrees_check(&ctx));
    checks.push(private_check());
    checks.push(loop_check(&ctx));
    checks.push(keep_awake_check(&ctx));
    checks.push(min_battery_check(&ctx));
    checks.push(telemetry_check(&ctx));
    checks.extend(update_row(&ctx));
    let ok = checks.iter().filter(|c| c.required).all(|c| c.ok);
    let report = Report { ok, checks };
    let mut text = String::new();
    for c in &report.checks {
        let mark = if c.ok {
            "ok  "
        } else if c.required {
            "FAIL"
        } else {
            "warn"
        };
        text.push_str(&format!("{mark} {:<10} {}\n", c.name, c.detail));
    }
    text.push_str(if report.ok { "doctor: OK" } else { "doctor: FAILED" });
    let rendered = Rendered::new(&report, text)?;
    if !report.ok {
        // Human and JSON output still carry the full report; the exit code signals failure.
        return Err(AppError::new(
            crate::output::ErrorCode::Validation,
            format!(
                "doctor failed: {}",
                report
                    .checks
                    .iter()
                    .filter(|c| c.required && !c.ok)
                    .map(|c| c.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    Ok(rendered)
}

#[cfg(test)]
mod tests {
    use super::{cargo_install_hint, gate_problem, program_exists};
    use klobuk_core::config::{GateCfg, GateWhen};
    use std::path::Path;

    /// An invented program `tool` under `dir`, runnable on this platform.
    fn program(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let file = dir.join(name);
        std::fs::write(&file, "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    const TOOL: &str = if cfg!(windows) { "tool.exe" } else { "tool" };

    fn gate(cmd: &[&str], shell: Option<&str>) -> GateCfg {
        GateCfg {
            name: "g".into(),
            cmd: cmd.iter().map(|s| s.to_string()).collect(),
            timeout_s: 30,
            shell: shell.map(str::to_owned),
            when: GateWhen::ALL.to_vec(),
            paths: None,
            slow_tests: None,
            slow_after_s: None,
        }
    }

    #[test]
    fn a_name_is_looked_up_in_path_and_a_path_under_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        program(&bin, TOOL);
        program(&dir.path().join("scripts"), TOOL);
        let path = bin.clone().into_os_string();
        let none = std::ffi::OsString::new();
        assert!(program_exists(dir.path(), "tool", &path));
        assert!(!program_exists(dir.path(), "tool", &none), "not on PATH");
        assert!(program_exists(dir.path(), "scripts/tool", &none));
        assert!(!program_exists(dir.path(), "scripts/other", &none));
    }

    #[test]
    fn a_shell_gate_needs_its_shell_only() {
        let dir = tempfile::tempdir().unwrap();
        program(
            &dir.path().join("bin"),
            if cfg!(windows) { "sh.exe" } else { "sh" },
        );
        let path = dir.path().join("bin").into_os_string();
        let check = |g: &GateCfg| gate_problem(dir.path(), g, &path, &mut None);
        assert_eq!(check(&gate(&["no-such-tool && echo ok"], Some("bash"))), None);
        let missing = check(&gate(&["Write-Output hi"], Some("pwsh"))).expect("no PowerShell here");
        let shell = if cfg!(windows) { "powershell" } else { "pwsh" };
        assert!(
            missing.starts_with(&format!("`{shell}` is not installed")),
            "{missing}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_script_is_named_with_the_way_to_start_it() {
        let dir = tempfile::tempdir().unwrap();
        program(&dir.path().join("bin"), "tool.cmd");
        let path = dir.path().join("bin").into_os_string();
        let found = gate_problem(dir.path(), &gate(&["tool", "test"], None), &path, &mut None);
        assert!(found.unwrap().contains("`tool.cmd` is there"));
        let named = gate_problem(dir.path(), &gate(&["tool.cmd"], None), &path, &mut None);
        assert_eq!(named, None);
    }

    #[test]
    fn a_missing_cargo_subcommand_names_how_to_install_it() {
        assert_eq!(
            cargo_install_hint("nextest"),
            "run `cargo install cargo-nextest --locked`"
        );
        assert_eq!(cargo_install_hint("clippy"), "run `rustup component add clippy`");
        assert_eq!(cargo_install_hint("audit"), "run `cargo install cargo-audit`");
    }
}
