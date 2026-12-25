//! The headless usage probe: `claude -p /usage`, asked while no factory session reports the account's
//! limits. Claude Code does not document `/usage` for `-p`, so everything here fails towards "unknown":
//! [`klobuk_core::limits::parse_usage`] takes both lines or nothing.
//!
//! The program is spawned without a shell (Git Bash turns the argument `/usage` into a path), in
//! `--safe-mode` (no hooks, plugins or MCP servers of the user), and its answer is checked for a model
//! request: `/usage` makes none.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use klobuk_core::config::LimitsCfg;
use klobuk_core::limits::{blind, parse_usage, probe_due, Reading};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ctx::{read_limits, record_limits, write_json};
use crate::telemetry;

/// The program to run in place of `claude`; `off` turns the probe off. The tests set it.
pub const ENV_PROBE: &str = "KLOBUK_USAGE_PROBE";

/// When the last probe ran and how it failed, next to the usage reading.
const STATE_FILE: &str = "limits-probe.json";
/// Held while a probe runs: the reading is shared by every repository of the user.
const LOCK_FILE: &str = "limits-probe.lock";
/// A lock this old was left by a process that died during its probe.
const STALE_LOCK: Duration = Duration::from_secs(180);
/// shortcut: the probe runs on the tick thread, so a hung `claude` stalls `klobuk serve` this long
/// once per interval; move it to a thread when serve must stay responsive during a probe.
const TIMEOUT: Duration = Duration::from_secs(60);
/// The wait after an answer that cost a model request: `/usage` is then no longer what it was.
const PAID_PAUSE_S: i64 = 86_400;

/// Without tools and on the cheapest model, should `/usage` ever be taken for a prompt.
const ARGS: [&str; 10] = [
    "-p",
    "/usage",
    "--output-format",
    "json",
    "--safe-mode",
    "--no-session-persistence",
    "--model",
    "haiku",
    "--tools",
    "",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    attempted_at: i64,
    failure: Option<String>,
    model_asked: bool,
}

/// What one run of the program gave: its standard output, or why there is none.
type Run = dyn Fn() -> Result<String, String> + Send + Sync;

pub struct Probe {
    run: Box<Run>,
}

impl Probe {
    pub fn new(run: impl Fn() -> Result<String, String> + Send + Sync + 'static) -> Probe {
        Probe { run: Box::new(run) }
    }

    /// The probe that runs `claude` in `cwd`; `None` when [`ENV_PROBE`] says `off`.
    pub fn from_env(cwd: &Path) -> Option<Probe> {
        let program = std::env::var_os(ENV_PROBE).filter(|v| !v.is_empty());
        if program.as_ref().is_some_and(|p| p == "off") {
            return None;
        }
        let (program, cwd) = (program.unwrap_or_else(|| "claude".into()), cwd.to_path_buf());
        Some(Probe::new(move || {
            let _ = std::fs::create_dir_all(&cwd);
            output_within(claude_command(program.clone(), &cwd), TIMEOUT)
        }))
    }

    /// Asks for the limits and stores them in the reading at `limits`, when that reading leaves a
    /// watched window unknown at `now`, the interval is over and no other probe is running.
    pub fn refresh(&self, limits: &Path, cfg: &LimitsCfg, now: i64) {
        if !wanted(limits, cfg, now) {
            return;
        }
        let Some(_lock) = Lock::take(limits.with_file_name(LOCK_FILE)) else {
            return;
        };
        // asked again under the lock: another process may have just been here
        if !wanted(limits, cfg, now) {
            return;
        }
        let mut state = State {
            attempted_at: now,
            ..State::default()
        };
        // written before the run, so that a crash in it does not mean a probe on every tick
        if let Err(e) = write_json(&limits.with_file_name(STATE_FILE), &state) {
            telemetry::warn(&format!(
                "klobuk: cannot record the usage probe, so none is run: {e}"
            ));
            return;
        }
        let outcome = (self.run)()
            .map_err(|why| (why, false))
            .and_then(|stdout| reading_of(&stdout, now))
            .and_then(|reading| {
                let stored = read_limits(limits).unwrap_or_default();
                record_limits(limits, reading.aligned_to(&stored))
                    .map_err(|e| (format!("the reading cannot be written: {e}"), false))
            });
        if let Err((why, model_asked)) = outcome {
            telemetry::warn(&format!(
                "klobuk: the usage probe failed, the limits stay unknown: {why}"
            ));
            state.failure = Some(why);
            state.model_asked = model_asked;
            if let Err(e) = write_json(&limits.with_file_name(STATE_FILE), &state) {
                telemetry::warn(&format!("klobuk: cannot record the usage probe: {e}"));
            }
        }
    }
}

fn state_of(limits: &Path) -> Option<State> {
    let text = std::fs::read_to_string(limits.with_file_name(STATE_FILE)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Why the newest probe next to `limits` brought nothing, and when it ran.
pub fn last_failure(limits: &Path) -> Option<(String, i64)> {
    let state = state_of(limits)?;
    Some((state.failure?, state.attempted_at))
}

fn wanted(limits: &Path, cfg: &LimitsCfg, now: i64) -> bool {
    if !blind(read_limits(limits).as_ref(), cfg, now) {
        return false;
    }
    let state = state_of(limits);
    let paid = state.as_ref().filter(|s| s.model_asked);
    if paid.is_some_and(|s| (0..PAID_PAUSE_S).contains(&(now - s.attempted_at))) {
        return false;
    }
    probe_due(state.map(|s| s.attempted_at), cfg.probe_interval_minutes, now)
}

/// The reading in the JSON answer of `claude`, or why there is none and whether a model was asked.
fn reading_of(stdout: &str, now: i64) -> Result<Reading, (String, bool)> {
    let failed = |why: &str| (why.to_string(), false);
    let parsed: Value = serde_json::from_str(stdout.trim()).map_err(|_| failed("the answer was not JSON"))?;
    // a list of messages ends with the result
    let answer = parsed.as_array().and_then(|a| a.last()).unwrap_or(&parsed);
    if answer["num_turns"].as_u64().is_some_and(|n| n > 0)
        || answer["total_cost_usd"].as_f64().is_some_and(|c| c > 0.0)
    {
        return Err((
            "it made a model request: the probe pauses for 24 h".to_string(),
            true,
        ));
    }
    if answer["is_error"].as_bool() != Some(false) {
        return Err(failed("claude reported an error"));
    }
    // the text itself is never quoted: it goes on to name local files and projects
    answer["result"]
        .as_str()
        .and_then(|text| parse_usage(text, now))
        .ok_or_else(|| failed("the /usage text was not understood"))
}

/// `claude -p /usage` in `cwd`, asked for its times in UTC.
fn claude_command(program: OsString, cwd: &Path) -> Command {
    let mut command = Command::new(program);
    klobuk_core::otel::withhold_keys(&mut command)
        .args(ARGS)
        .env("TZ", "UTC")
        .current_dir(cwd);
    command
}

/// The standard output of `command`, which is stopped after `timeout`.
fn output_within(mut command: Command, timeout: Duration) -> Result<String, String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => "claude is not installed or not on PATH".to_string(),
            _ => format!("claude cannot be started: {e}"),
        })?;
    let deadline = Instant::now() + timeout;
    let (sender, receiver) = mpsc::channel();
    if let Some(mut stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = stdout.read_to_end(&mut text);
            let _ = sender.send(String::from_utf8_lossy(&text).into_owned());
        });
    }
    let late = || format!("no answer within {} s", timeout.as_secs());
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            outcome => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(match outcome {
                    Err(e) => format!("claude cannot be waited for: {e}"),
                    Ok(_) => late(),
                });
            }
        }
    };
    if !status.success() {
        return Err(match status.code() {
            Some(code) => format!("claude ended with exit code {code}"),
            None => "claude was stopped".to_string(),
        });
    }
    // a process it left behind can hold the pipe open
    receiver.recv_timeout(Duration::from_secs(5)).map_err(|_| late())
}

/// The lock file of a running probe, removed when the probe ends.
struct Lock(PathBuf);

impl Lock {
    fn take(path: PathBuf) -> Option<Lock> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            let _ = std::fs::create_dir_all(dir);
        }
        let stale = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| SystemTime::now().duration_since(at).ok())
            .is_some_and(|age| age > STALE_LOCK);
        if stale {
            let _ = std::fs::remove_file(&path);
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .ok()
            .map(|_| Lock(path))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::read_limits;
    use klobuk_core::limits::{Source, WindowKind};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use time::macros::datetime;

    const NOW: i64 = datetime!(2030-01-07 14:00 UTC).unix_timestamp();

    /// What `claude -p /usage --output-format json` prints, with invented numbers.
    fn answer(turns: u64, cost: f64, result: &str) -> String {
        serde_json::json!({
            "type": "result", "is_error": false, "num_turns": turns,
            "total_cost_usd": cost, "result": result,
        })
        .to_string()
    }

    fn usage_answer() -> String {
        answer(
            0,
            0.0,
            "Current session: 41% used · resets Jan 7, 6:20pm (UTC)\n\
             Current week (all models): 63% used · resets Jan 12, 12am (UTC)\n",
        )
    }

    /// A probe that hands back `outcome` and counts its runs.
    fn fake(outcome: Result<String, String>) -> (Probe, Arc<AtomicUsize>) {
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        let probe = Probe::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            outcome.clone()
        });
        (probe, runs)
    }

    fn limits_in(dir: &tempfile::TempDir) -> std::path::PathBuf {
        dir.path().join("limits.json")
    }

    #[test]
    fn a_probe_stores_its_reading_dated_and_marked_and_runs_once_per_interval() {
        let dir = tempfile::tempdir().unwrap();
        let limits = limits_in(&dir);
        let (probe, runs) = fake(Ok(usage_answer()));
        let cfg = LimitsCfg::default();

        probe.refresh(&limits, &cfg, NOW);
        let week = read_limits(&limits).unwrap().window(WindowKind::Weekly).unwrap();
        assert_eq!(
            (week.used_percentage, week.observed_at, week.source),
            (63.0, NOW, Source::Probe)
        );
        assert_eq!(last_failure(&limits), None);

        // a valid reading: not asked, however long ago the last probe was
        probe.refresh(&limits, &cfg, NOW + 299);
        // the reading has aged out, and the interval is over
        probe.refresh(&limits, &cfg, NOW + 301);
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_failure_leaves_the_limits_unknown_is_kept_and_waits_for_the_interval() {
        let dir = tempfile::tempdir().unwrap();
        let limits = limits_in(&dir);
        let cfg = LimitsCfg::default();
        for (outcome, says) in [
            (Err("no answer within 60 s".into()), "no answer within 60 s"),
            (Ok("not json".into()), "the answer was not JSON"),
            (
                Ok(answer(0, 0.0, "Usage: 41%")),
                "the /usage text was not understood",
            ),
            (
                Ok(serde_json::json!({ "is_error": true, "result": "x" }).to_string()),
                "claude reported an error",
            ),
        ] {
            let _ = std::fs::remove_file(dir.path().join("limits-probe.json"));
            let (probe, runs) = fake(outcome);
            probe.refresh(&limits, &cfg, NOW);
            probe.refresh(&limits, &cfg, NOW + 299);
            assert_eq!(runs.load(Ordering::SeqCst), 1, "{says}");
            assert_eq!(read_limits(&limits), None, "{says}");
            assert_eq!(last_failure(&limits), Some((says.to_string(), NOW)));
            probe.refresh(&limits, &cfg, NOW + 300);
            assert_eq!(runs.load(Ordering::SeqCst), 2, "{says}");
        }
    }

    #[test]
    fn an_answer_that_cost_a_model_request_is_dropped_and_stops_the_probe_for_a_day() {
        for (turns, cost) in [(1, 0.0), (0, 0.02)] {
            let dir = tempfile::tempdir().unwrap();
            let limits = limits_in(&dir);
            let text = "Current session: 41% used · resets Jan 7, 6:20pm (UTC)\n\
                        Current week (all models): 63% used · resets Jan 12, 12am (UTC)";
            let (probe, runs) = fake(Ok(answer(turns, cost, text)));
            let cfg = LimitsCfg::default();
            probe.refresh(&limits, &cfg, NOW);
            assert_eq!(read_limits(&limits), None);
            assert!(last_failure(&limits).unwrap().0.contains("model request"));
            probe.refresh(&limits, &cfg, NOW + 86_399);
            assert_eq!(runs.load(Ordering::SeqCst), 1);
            probe.refresh(&limits, &cfg, NOW + 86_400);
            assert_eq!(runs.load(Ordering::SeqCst), 2);
        }
    }

    #[test]
    fn two_probes_never_run_at_the_same_time() {
        let dir = tempfile::tempdir().unwrap();
        let limits = limits_in(&dir);
        let cfg = LimitsCfg::default();
        let (second, second_runs) = fake(Ok(usage_answer()));
        let other = limits.clone();
        // the second one asks while the first one is inside its run, with an interval already over
        let first = Probe::new(move || {
            let _ = std::fs::remove_file(other.with_file_name("limits-probe.json"));
            second.refresh(&other, &LimitsCfg::default(), NOW);
            Ok(usage_answer())
        });
        first.refresh(&limits, &cfg, NOW);
        assert_eq!(second_runs.load(Ordering::SeqCst), 0);
        assert!(read_limits(&limits).is_some());
        assert!(!dir.path().join("limits-probe.lock").exists(), "released");
    }

    #[test]
    fn the_lock_of_a_probe_that_died_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let limits = limits_in(&dir);
        let lock = dir.path().join("limits-probe.lock");
        let file = std::fs::File::create(&lock).unwrap();
        file.set_modified(std::time::SystemTime::now() - STALE_LOCK - Duration::from_secs(1))
            .unwrap();
        drop(file);
        let (probe, runs) = fake(Ok(usage_answer()));
        probe.refresh(&limits, &LimitsCfg::default(), NOW);
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(!lock.exists());
    }

    #[test]
    fn with_an_interval_of_zero_nothing_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let (probe, runs) = fake(Ok(usage_answer()));
        let cfg = LimitsCfg {
            probe_interval_minutes: 0,
            ..LimitsCfg::default()
        };
        probe.refresh(&limits_in(&dir), &cfg, NOW);
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    /// Not a test: the program the next two tests run in place of `claude`.
    #[test]
    #[ignore = "helper process of the runner tests"]
    fn helper_process() {
        match std::env::var("KLOBUK_PROBE_HELPER").as_deref() {
            Ok("sleep") => std::thread::sleep(Duration::from_secs(30)),
            Ok("tz") => println!("zone={}", std::env::var("TZ").unwrap_or_default()),
            _ => {}
        }
    }

    fn helper(mode: &str, timeout: Duration) -> Result<String, String> {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "usage_probe::tests::helper_process",
                "--ignored",
                "--nocapture",
            ])
            .env("KLOBUK_PROBE_HELPER", mode);
        output_within(command, timeout)
    }

    #[test]
    fn a_program_that_does_not_answer_in_time_is_stopped() {
        let started = std::time::Instant::now();
        let outcome = helper("sleep", Duration::from_millis(300));
        assert_eq!(outcome, Err("no answer within 0 s".to_string()));
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn the_program_gets_its_arguments_unchanged_and_is_asked_for_utc() {
        let command = claude_command("claude".into(), Path::new("."));
        let args: Vec<_> = command.get_args().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "-p",
                "/usage",
                "--output-format",
                "json",
                "--safe-mode",
                "--no-session-persistence",
                "--model",
                "haiku",
                "--tools",
                ""
            ]
        );
        let zone = command.get_envs().find(|(k, _)| *k == "TZ").and_then(|(_, v)| v);
        assert_eq!(zone, Some(std::ffi::OsStr::new("UTC")));
        let told = helper("tz", Duration::from_secs(30)).unwrap();
        assert!(told.contains("zone="), "{told}");
    }

    #[test]
    fn a_program_that_is_not_there_is_named_as_such() {
        let command = std::process::Command::new("klobuk-no-such-program");
        assert_eq!(
            output_within(command, Duration::from_secs(1)),
            Err("claude is not installed or not on PATH".to_string())
        );
    }
}
