//! Gate runner: runs configured commands in a directory with a timeout, stopping at the first failure.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use klobuk_core::config::{GateCfg, GateWhen};
use klobuk_core::{GateResult, GateSpec};

const TAIL_LINES: usize = 40;
/// How many failing tests the summary at the end of a cut tail names (see `failed_summary`).
const SUMMARY_MAX_TESTS: usize = 20;
/// The first line of the block [`failed_summary`] adds to a tail.
const SUMMARY_HEADER: &str = "[klobuk] failed tests of this run:";
/// How long to wait for the output pipes to close once the gate has exited or been killed. A
/// descendant of the gate (`sh -c`, `cargo test`, ...) can inherit the pipes and keep them open long
/// after the gate itself is gone; whatever was read by then is the output.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
/// `link.exe` cannot open a just-written test executable while the AV scanner holds it.
const LINKER_LOCK_MARKER: &str = "LNK1104";
/// How many attempts may fail on a linker lock without making progress before the gate gives up.
const LINKER_LOCK_ATTEMPTS: u32 = 5;
/// Hard cap on reruns after a linker lock, progress or not, so a gate can never loop forever (each
/// attempt is still bounded by the gate's own `timeout_s`).
const LINKER_LOCK_MAX_RERUNS: u32 = 12;
/// Pauses before reruns 1..=4 when a locked file exists and is moved aside (2 s, 4 s, 6 s, 8 s):
/// the scanner needs a moment before the file can be touched.
const LINKER_LOCK_PAUSES_MOVED: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(6),
    Duration::from_secs(8),
];
/// Pauses before reruns 1..=4 when the file named by the linker does not exist (or no path could be
/// read): the scanner holds the name of a just-deleted executable, nothing can be moved, so only
/// time helps.
const LINKER_LOCK_PAUSES_ABSENT: [Duration; 4] = [
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(60),
];
/// How long to keep trying to move a locked file aside (1 s between tries).
const LINKER_LOCK_MOVE_TRIES: u32 = 10;
/// The libtest warning is `test <name> has been running for over <n> seconds`; this is the middle.
const SLOW_MARKER: &str = " has been running for over ";
/// libtest's own threshold, used in the header when no warning said otherwise.
const SLOW_DEFAULT_SECS: u64 = 60;
/// How many slow tests the header of a stopped gate names before it says `... and N more`.
const SLOW_MAX_LISTED: usize = 50;
/// nextest right-aligns the status word of a line in this many columns: `{:>12} [`. What a test
/// printed is indented by four more, so it does not read as a status line.
/// shortcut: a test that prints a status line indented by exactly four columns less than nextest's
/// own is still read as one; follow the `stdout` blocks if a suite ever does that.
const NEXTEST_STATUS_WIDTH: usize = 12;
/// How often the poll loop looks at the process and at the new output.
const POLL: Duration = Duration::from_millis(50);

fn tail(s: &str) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(TAIL_LINES);
    lines[start..].join("\n")
}

/// The program a `shell = "..."` setting runs the gate command through, `None` for no shell (the
/// command then starts directly). Windows PowerShell is `powershell`; PowerShell 7, the only one on
/// Linux and macOS, is `pwsh`.
fn shell_program(shell: &str, windows: bool) -> Option<&'static str> {
    match shell {
        "pwsh" | "powershell" => Some(if windows { "powershell" } else { "pwsh" }),
        "sh" | "bash" => Some("sh"),
        _ => None,
    }
}

/// Takes the loop's `OTEL_*` variables out of a gate: it runs code a worker has just written, which
/// must neither read the key of the receiver nor find the receiver. A gate that needs one of them
/// sets it in its own command.
fn withhold_telemetry(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().to_ascii_uppercase().starts_with("OTEL_") {
            command.env_remove(name);
        }
    }
}

fn build_for(spec: &GateSpec, windows: bool) -> Option<Command> {
    let mut command = command_for(spec, windows)?;
    withhold_telemetry(&mut command);
    Some(command)
}

/// The command that runs `spec` on Windows (`windows`) or elsewhere; [`build`] picks the real one.
fn command_for(spec: &GateSpec, windows: bool) -> Option<Command> {
    let line = spec.cmd.join(" ");
    match spec
        .shell
        .as_deref()
        .and_then(|s| shell_program(s, windows).map(|p| (s, p)))
    {
        Some(("pwsh" | "powershell", program)) => {
            let mut c = Command::new(program);
            c.args(["-NoProfile", "-NonInteractive", "-Command", &line]);
            Some(c)
        }
        Some((_, program)) => {
            let mut c = Command::new(program);
            c.args(["-c", &line]);
            Some(c)
        }
        None => {
            let (prog, rest) = spec.cmd.split_first()?;
            let mut c = Command::new(prog);
            c.args(rest);
            Some(c)
        }
    }
}

/// The program a gate with this `cmd` and `shell` starts: the shell, else the first word of `cmd`.
/// `None` for a gate with nothing to start.
pub fn gate_program(cmd: &[String], shell: Option<&str>) -> Option<String> {
    shell
        .and_then(|s| shell_program(s, cfg!(windows)))
        .map(str::to_string)
        .or_else(|| cmd.first().cloned())
}

fn build(spec: &GateSpec) -> Option<Command> {
    build_for(spec, cfg!(windows))
}

/// Why `program` could not be started for `spec`. A gate that asked for a shell names the shell
/// program (the gate command is not what is missing) and the setting that asked for it.
fn start_error(spec: &GateSpec, program: &str, e: &std::io::Error) -> String {
    match spec.shell.as_deref().filter(|s| shell_program(s, cfg!(windows)).is_some()) {
        Some(shell) => format!(
            "cannot start `{program}`: {e}; gate `{}` asked for it through `shell = \"{shell}\"`, is it installed and on PATH?",
            spec.name
        ),
        None => format!("cannot start `{}`: {e}", spec.cmd.join(" ")),
    }
}

/// Reads one output pipe on its own thread into a shared buffer, so the bytes read so far stay
/// available when the pipe never reaches EOF.
struct Drain {
    buf: Arc<Mutex<Vec<u8>>>,
    eof: Receiver<()>,
}

impl Drain {
    fn start<R: Read + Send + 'static>(mut pipe: R) -> Self {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let (done, eof) = mpsc::channel();
        let sink = Arc::clone(&buf);
        thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => sink
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = done.send(());
        });
        Self { buf, eof }
    }

    /// The complete lines read since the last call. `from` is the caller's offset into the buffer and
    /// moves past them; a line still being written is left for the next call.
    fn new_lines(&self, from: &mut usize) -> Vec<String> {
        let bytes = self.buf.lock().unwrap_or_else(PoisonError::into_inner);
        let end = bytes[*from..]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(*from, |i| *from + i + 1);
        let text = String::from_utf8_lossy(&bytes[*from..end]).into_owned();
        *from = end;
        text.lines().map(str::to_owned).collect()
    }

    /// Waits for EOF until `deadline` and returns what was read (lossy UTF-8). When the pipe is still
    /// open at the deadline its thread is left to finish on its own once the last holder lets go.
    fn collect(self, deadline: Instant) -> String {
        let _ = self
            .eof
            .recv_timeout(deadline.saturating_duration_since(Instant::now()));
        let bytes = self.buf.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// `(test name, seconds)` of a libtest hang warning (`test a::b has been running for over 60 seconds`).
fn slow_test_line(line: &str) -> Option<(&str, u64)> {
    let (name, rest) = line.trim().strip_prefix("test ")?.split_once(SLOW_MARKER)?;
    let secs = rest.strip_suffix(" seconds")?.trim().parse().ok()?;
    (!name.is_empty() && !name.contains(char::is_whitespace)).then_some((name, secs))
}

/// A line without the ANSI colour codes cargo and nextest add under `CARGO_TERM_COLOR=always`.
fn uncolored(line: &str) -> Cow<'_, str> {
    if !line.contains('\x1b') {
        return Cow::Borrowed(line);
    }
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // `ESC [ ... <letter>`
            chars.by_ref().find(char::is_ascii_alphabetic);
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// `(status, time, rest)` of a nextest status line, `rest` being `<binary id> <test name>`.
fn nextest_line(line: &str) -> Option<(&str, &str, &str)> {
    let status = line.get(..NEXTEST_STATUS_WIDTH)?;
    if status.ends_with(' ') {
        return None;
    }
    let (time, rest) = line
        .get(NEXTEST_STATUS_WIDTH..)?
        .strip_prefix(" [")?
        .split_once(']')?;
    let rest = rest.trim_start();
    // the progress counter `( 3/12)`, `(───)` while the test runs; some lines have none
    let rest = match rest.strip_prefix('(') {
        Some(counter) => counter.split_once(')')?.1.trim_start(),
        None => rest,
    };
    Some((status.trim_start(), time, rest.trim_end()))
}

/// The binary and the name of a test from `<binary id> <test name>`. A binary id is the package
/// alone for its library, `package::bin/x`, `::example/x`, `::bench/x`, or `package::x` for the
/// integration test `tests/x.rs`.
fn nextest_test(rest: &str) -> Option<(TestBinary, &str)> {
    let (id, name) = rest.split_once(' ')?;
    let unit = |package: &str| TestBinary::Unit {
        krate: package.to_string(),
    };
    let binary = match id.split_once("::") {
        None => unit(id),
        Some((package, target)) => {
            let file = match target.split_once('/') {
                Some(("bin", _)) => return Some((unit(package), name.trim())),
                Some(("example", x)) => format!("examples/{x}.rs"),
                Some(("bench", x)) => format!("benches/{x}.rs"),
                _ => format!("tests/{target}.rs"),
            };
            TestBinary::Integration { file }
        }
    };
    Some((binary, name.trim()))
}

/// Whether a status word of nextest reports a failed test (`Some(true)`), a passed one
/// (`Some(false)`, which takes back an earlier failed try) or neither.
fn nextest_failed(status: &str) -> Option<bool> {
    if let Some(retry) = status.strip_prefix("TRY ") {
        // `TRY 2 PASS`, `TRY 2 FAIL`, `TRY 2 TMT`, `TRY 2 SEGV`, ...
        return match retry.split_once(' ')?.1 {
            "PASS" | "LEAK" => Some(false),
            "SLOW" | "TRMNTG" => None,
            _ => Some(true),
        };
    }
    match status {
        "FAIL" | "FAIL + LEAK" | "XFAIL" | "LEAK-FAIL" | "TIMEOUT" | "ABORT" => Some(true),
        // a Unix signal (`SIGSEGV`, `ABORT SIG 40`) or a flaky test the config counts as failed
        s if s.starts_with("SIG") || s.starts_with("ABORT SIG") || s.starts_with("FLKY-FL ") => Some(true),
        s if s.starts_with("FLAKY ") => Some(false),
        _ => None,
    }
}

/// `(failed, binary, name)` of a nextest line that reports how a test ended.
fn nextest_result(line: &str) -> Option<(bool, TestBinary, &str)> {
    let (status, _, rest) = nextest_line(line)?;
    let failed = nextest_failed(status)?;
    let (binary, name) = nextest_test(rest)?;
    Some((failed, binary, name))
}

/// `(test name, seconds)` of a nextest `SLOW [> 60.000s]` line (`TRY 2 SLOW` on a retry).
fn nextest_slow_line(line: &str) -> Option<(&str, u64)> {
    let (status, time, rest) = nextest_line(line)?;
    if status != "SLOW" && !(status.starts_with("TRY ") && status.ends_with(" SLOW")) {
        return None;
    }
    let secs: f64 = time.strip_prefix('>')?.trim().strip_suffix('s')?.parse().ok()?;
    Some((nextest_test(rest)?.1, secs as u64))
}

/// The tests a gate has reported as slow so far, in the order first seen, each once.
#[derive(Default)]
struct SlowTests {
    names: Vec<String>,
    /// The threshold the first warning named (libtest says 60, nextest its `slow-timeout`).
    secs: Option<u64>,
    /// When this runner first saw a warning; `slow_after_s` counts from here.
    first_seen: Option<Instant>,
}

impl SlowTests {
    fn feed(&mut self, line: &str) {
        let line = uncolored(line);
        let Some((name, secs)) = slow_test_line(&line).or_else(|| nextest_slow_line(&line)) else {
            return;
        };
        if !self.names.iter().any(|n| n == name) {
            self.names.push(name.to_string());
        }
        self.secs.get_or_insert(secs);
        self.first_seen.get_or_insert_with(Instant::now);
    }

    /// Whether one of the gate's two limits is reached; a gate without limits never gives up.
    fn limit_hit(&self, spec: &GateSpec) -> bool {
        let enough = spec
            .slow_tests
            .is_some_and(|n| self.names.len() >= n.max(1) as usize);
        let old = spec
            .slow_after_s
            .zip(self.first_seen)
            .is_some_and(|(s, seen)| seen.elapsed() >= Duration::from_secs(s));
        enough || old
    }

    /// `gate `x` <what>: N tests ran for more than 60 s:` and the names one per line; `None` when no
    /// test was reported slow.
    fn header(&self, gate: &str, what: &str) -> Option<String> {
        if self.names.is_empty() {
            return None;
        }
        let n = self.names.len();
        let mut out = format!(
            "gate `{gate}` {what}: {n} {} ran for more than {} s:",
            if n == 1 { "test" } else { "tests" },
            self.secs.unwrap_or(SLOW_DEFAULT_SECS)
        );
        for name in self.names.iter().take(SLOW_MAX_LISTED) {
            out.push('\n');
            out.push_str(name);
        }
        if n > SLOW_MAX_LISTED {
            out.push_str(&format!("\n... and {} more", n - SLOW_MAX_LISTED));
        }
        Some(out)
    }
}

/// Why a gate was stopped by the runner instead of finishing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Timeout,
    SlowTests,
}

/// Kills `child` and everything it started. `Child::kill` ends only the process itself, and a test
/// harness starts `klobuk serve` children of its own that would run on for as long as they like.
fn kill_tree(child: &mut Child) {
    let pid = child.id();
    #[cfg(windows)]
    let mut tree = {
        let mut c = Command::new("taskkill");
        c.args(["/PID", &pid.to_string(), "/T", "/F"]);
        c
    };
    // the gate leads its own process group (see `run_gate`), so `-<pid>` addresses the whole tree;
    // the `kill` of the shell, because a minimal Linux has no program of that name
    #[cfg(not(windows))]
    let mut tree = {
        let mut c = Command::new("sh");
        c.args(["-c", "kill -s KILL -- \"$1\"", "sh", &format!("-{pid}")]);
        c
    };
    let _ = klobuk_core::otel::withhold_keys(&mut tree)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

/// What a gate run tells whoever watches it while it goes on (see [`run_gates_watched`]).
#[derive(Debug, Clone, Copy)]
pub enum GateEvent<'a> {
    /// The gate `.0` is about to start.
    Started(&'a str),
    /// The complete output lines the gate in flight wrote since the last event. Sent every poll, also
    /// with no lines at all, so a watcher that writes them down can tell a quiet gate from a dead runner.
    Output(&'a [String]),
    /// The gate is over (a rerun after a linker lock is part of the same gate).
    Finished(&'a GateResult),
}

/// Runs one gate; never panics. After the gate exits or is killed it waits at most [`DRAIN_GRACE`]
/// for its output, so a descendant that holds the pipes open cannot delay the result. The process
/// start itself is not bounded: the timeout clock runs from before it, so a slow start only means
/// the timeout is already due when the gate finally runs.
pub fn run_gate(spec: &GateSpec, cwd: &Path) -> GateResult {
    run_gate_watched(spec, cwd, &mut |_| {})
}

/// [`run_gate`] that tells `watch` the output as it comes ([`GateEvent::Output`] only: the caller of a
/// single gate knows when it starts and ends).
pub fn run_gate_watched(spec: &GateSpec, cwd: &Path, watch: &mut dyn FnMut(GateEvent)) -> GateResult {
    let started = Instant::now();
    let fail = |tail: String| GateResult {
        name: spec.name.clone(),
        ok: false,
        exit_code: None,
        duration_ms: started.elapsed().as_millis() as u64,
        tail,
        attempts: 1,
        skipped: None,
    };
    let Some(mut cmd) = build(spec) else {
        return fail("gate has an empty cmd".into());
    };
    let program = cmd.get_program().to_string_lossy().into_owned();
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // own process group, so `kill_tree` can end the gate and everything it started in one go
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return fail(start_error(spec, &program, &e)),
    };
    let t_out = Drain::start(child.stdout.take().expect("piped"));
    let t_err = Drain::start(child.stderr.take().expect("piped"));
    let timeout = Duration::from_secs(spec.timeout_s.max(1));
    let mut stop = None;
    let mut slow = SlowTests::default();
    let (mut seen_out, mut seen_err) = (0, 0);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if started.elapsed() >= timeout => {
                kill_tree(&mut child);
                stop = Some(Stop::Timeout);
                break None;
            }
            Ok(None) => {
                let mut lines = t_out.new_lines(&mut seen_out);
                lines.extend(t_err.new_lines(&mut seen_err));
                for line in &lines {
                    slow.feed(line);
                }
                watch(GateEvent::Output(&lines));
                if slow.limit_hit(spec) {
                    kill_tree(&mut child);
                    stop = Some(Stop::SlowTests);
                    break None;
                }
                thread::sleep(POLL);
            }
            Err(_) => break None,
        }
    };
    let drain_until = Instant::now() + DRAIN_GRACE;
    let stdout = t_out.collect(drain_until);
    let stderr = t_err.collect(drain_until);
    let mut combined = stdout;
    if !stderr.trim().is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    if stop.is_some() {
        // what the poll loop did not get to see before the gate was killed
        combined.lines().for_each(|l| slow.feed(l));
    }
    match stop {
        Some(Stop::Timeout) => combined.push_str(&format!(
            "\n{}timeout after {}s",
            kill_prefix(&spec.name),
            spec.timeout_s
        )),
        Some(Stop::SlowTests) => combined.push_str(&format!(
            "\n{}stopped early on slow tests ({})",
            kill_prefix(&spec.name),
            [
                spec.slow_tests.map(|n| format!("slow_tests = {n}")),
                spec.slow_after_s.map(|s| format!("slow_after_s = {s}")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ")
        )),
        None => {}
    }
    let exit_code = status.and_then(|s| s.code());
    let ok = stop.is_none() && exit_code == Some(0);
    let mut cut = tail(&combined);
    if !ok {
        if let Some(summary) = failed_summary(&combined, &cut) {
            cut.push('\n');
            cut.push_str(&summary);
        }
        let header = match stop {
            Some(Stop::Timeout) => slow.header(&spec.name, &format!("timed out after {}s", spec.timeout_s)),
            Some(Stop::SlowTests) => slow.header(&spec.name, "stopped"),
            None => None,
        };
        if let Some(header) = header {
            cut = format!("{header}\n{cut}");
        }
    }
    GateResult {
        name: spec.name.clone(),
        ok,
        exit_code,
        duration_ms: started.elapsed().as_millis() as u64,
        tail: cut,
        attempts: 1,
        skipped: None,
    }
}

/// Why a failed gate says nothing about the code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InfraStop {
    /// The runner killed it at its `timeout_s`.
    Timeout { limit_s: u64 },
    /// The runner killed it on its `slow_tests` or `slow_after_s` limit.
    SlowTests,
    /// The linker could not open a file (see [`linker_lock`]).
    LinkerLock,
    /// It has no exit code and the runner did not stop it: killed from outside, or never started.
    NoExitCode { last_line: Option<String> },
}

impl InfraStop {
    /// The name of the reason in event payloads.
    pub fn code(&self) -> &'static str {
        match self {
            InfraStop::Timeout { .. } => "timeout",
            InfraStop::SlowTests => "slow_tests",
            InfraStop::LinkerLock => "linker_lock",
            InfraStop::NoExitCode { .. } => "no_exit_code",
        }
    }
}

impl std::fmt::Display for InfraStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InfraStop::Timeout { limit_s } => write!(f, "it ran past its timeout of {limit_s} s"),
            InfraStop::SlowTests => f.write_str("klobuk stopped it early because tests ran too long"),
            InfraStop::LinkerLock => {
                write!(f, "the linker could not open a file ({LINKER_LOCK_MARKER})")
            }
            InfraStop::NoExitCode { last_line } => {
                f.write_str("it ended without an exit code and klobuk did not stop it; ")?;
                match last_line {
                    Some(line) => write!(f, "its last output line: {line}"),
                    None => f.write_str("it printed nothing"),
                }
            }
        }
    }
}

/// The line the runner appends to the output of a gate it kills, up to the reason.
fn kill_prefix(gate: &str) -> String {
    format!("[klobuk] gate `{gate}` killed: ")
}

/// Why `r` counts as stopped by the infrastructure; `None` for a passed gate and for a real failure.
pub fn infra_stop(r: &GateResult) -> Option<InfraStop> {
    // a skipped gate has no exit code because it never started
    if r.skipped.is_some() {
        return None;
    }
    if r.ok {
        return None;
    }
    if r.exit_code.is_none() {
        let prefix = kill_prefix(&r.name);
        if let Some(why) = r.tail.lines().rev().find_map(|l| l.strip_prefix(&prefix)) {
            if why.starts_with("stopped early on slow tests") {
                return Some(InfraStop::SlowTests);
            }
            let limit = why
                .strip_prefix("timeout after ")
                .and_then(|w| w.strip_suffix('s'));
            if let Some(limit_s) = limit.and_then(|n| n.parse().ok()) {
                return Some(InfraStop::Timeout { limit_s });
            }
        }
    }
    if linker_lock(&r.tail) {
        return Some(InfraStop::LinkerLock);
    }
    r.exit_code.is_none().then(|| InfraStop::NoExitCode {
        last_line: last_output_line(&r.tail),
    })
}

/// The last line the gate itself printed: what the runner appended is not it.
fn last_output_line(tail: &str) -> Option<String> {
    tail.lines()
        .take_while(|l| !l.starts_with(SUMMARY_HEADER))
        .filter(|l| !l.starts_with("[klobuk] "))
        .map(|l| uncolored(l).trim().to_string())
        .filter(|l| !l.is_empty())
        .last()
}

/// Whether `line` is the linker's own report of a file it could not open: `LINK : fatal error
/// LNK1104: ...`, also as rustc quotes it (`= note: `) or msbuild numbers it (`12>`). Text that
/// merely contains those words (an assertion message, an error that quotes it) is not.
fn linker_line(line: &str) -> bool {
    let line = uncolored(line);
    let line = line.trim_start();
    let line = line.strip_prefix("= note: ").unwrap_or(line).trim_start();
    let line = match line.split_once('>') {
        Some((node, rest)) if !node.is_empty() && node.bytes().all(|b| b.is_ascii_digit()) => rest,
        _ => line,
    };
    line.split_once(" : fatal error LNK1104")
        .is_some_and(|(origin, _)| origin == "LINK" || origin.ends_with(".obj"))
}

/// Whether the gate failed because the linker could not open a file: a [`linker_line`], no panic and
/// no failed test. `cargo test` and nextest link their binaries before the first test starts, so a
/// failed test or a panic means such a line is something a test printed. Doc tests are the exception:
/// rustdoc links each one while the tests run (see [`only_unlinked_doc_tests`]).
fn linker_lock(output: &str) -> bool {
    if !output.lines().any(linker_line) || output.lines().any(|l| l.contains("panicked at ")) {
        return false;
    }
    let failed = failed_tests(output);
    failed.is_empty() || only_unlinked_doc_tests(output, &failed)
}

/// Whether every failed test is a doc test that rustdoc could not build because of the linker: each
/// `---- <name> stdout ----` block holds a [`linker_line`] followed by rustdoc's verdict.
/// shortcut: a block the tail cut away is not looked at; if a doc test that ran and failed hides
/// behind a locked one, read the blocks from the whole output instead of the tail.
fn only_unlinked_doc_tests(output: &str, failed: &[FailedTest]) -> bool {
    // a doc test is named `<file> - <item> (line <n>)`
    if !failed.iter().all(|t| t.name.contains(" (line ")) {
        return false;
    }
    let (mut in_block, mut linker, mut unlinked, mut found) = (false, false, false, false);
    for line in output.lines() {
        let line = uncolored(line);
        let line = line.trim_end();
        let header = line.starts_with("---- ") && line.ends_with(" stdout ----");
        if header || line == "failures:" {
            if in_block && !unlinked {
                return false;
            }
            (in_block, linker, unlinked) = (header, false, false);
        } else if linker_line(line) {
            linker = true;
        } else if linker && line == "Couldn't compile the test." {
            (unlinked, found) = (true, true);
        }
    }
    found && (!in_block || unlinked)
}

/// Quote characters a localized linker may put around the path: ASCII `"` and `'`, Polish „ ”, the
/// English “ ”, French « » and Japanese 「 」.
const QUOTE_CHARS: &[char] = &['"', '\'', '„', '”', '“', '«', '»', '「', '」'];

/// The `.exe` path on one `LNK1104` line, whatever language the linker message is in.
///
/// The path ends after the last `.exe` of the line (any case). It starts at the first Windows drive
/// path (`X:\` or `X:/`) on the line, which skips the sentence before it (the French
/// `d'ouvrir le fichier «...»` has an apostrophe that is not a quote); a path without a drive letter
/// must be quoted and starts after the last quote character before its end. An unquoted relative
/// name carries no reliable start, so it is not taken.
fn exe_path_on_line(line: &str) -> Option<&str> {
    let end = line.to_ascii_lowercase().rfind(".exe")? + ".exe".len();
    let head = &line[..end];
    let bytes = head.as_bytes();
    let drive = (0..bytes.len().saturating_sub(2)).find(|&i| {
        bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && matches!(bytes[i + 2], b'\\' | b'/')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
    });
    let start = match drive {
        Some(i) => i,
        None => {
            let quote = head.rfind(QUOTE_CHARS)?;
            quote + head[quote..].chars().next()?.len_utf8()
        }
    };
    let path = head[start..].trim();
    (!path.is_empty()).then_some(path)
}

/// Files `link.exe` could not open, taken from the path on each `LNK1104` line.
fn locked_files(output: &str) -> Vec<std::path::PathBuf> {
    output
        .lines()
        .filter(|l| linker_line(l))
        .filter_map(exe_path_on_line)
        .map(std::path::PathBuf::from)
        .collect()
}

/// Moves a locked executable to `<name>.locked.old` so the linker can write a fresh file; the
/// scanner lets go of the old one eventually, so the rename itself is retried for a while.
/// Returns `(moved, still_locked)`.
fn move_locked_aside(output: &str) -> (Vec<String>, Vec<String>) {
    let mut moved = Vec::new();
    let mut stuck = Vec::new();
    for p in locked_files(output) {
        let shown = p.to_string_lossy().replace('\\', "/");
        if !p.exists() {
            continue;
        }
        let mut aside = p.clone().into_os_string();
        aside.push(".locked.old");
        let _ = std::fs::remove_file(&aside);
        let mut done = false;
        for try_no in 1..=LINKER_LOCK_MOVE_TRIES {
            if std::fs::rename(&p, &aside).is_ok() {
                done = true;
                break;
            }
            if try_no < LINKER_LOCK_MOVE_TRIES {
                thread::sleep(Duration::from_secs(1));
            }
        }
        if done {
            moved.push(shown);
        } else {
            stuck.push(shown);
        }
    }
    (moved, stuck)
}

/// How long to wait before each rerun after a linker lock; index `n - 1` is the pause before rerun
/// `n`, the last entry repeats if a schedule is shorter than the number of reruns.
#[derive(Debug, Clone, Copy)]
pub struct LinkerLockPauses<'a> {
    /// Used when a locked file exists and is moved aside.
    pub moved: &'a [Duration],
    /// Used when the file named by the linker does not exist (or no path could be read).
    pub absent: &'a [Duration],
}

impl LinkerLockPauses<'static> {
    /// The real schedules that [`run_gates`] uses.
    pub const DEFAULT: Self = Self {
        moved: &LINKER_LOCK_PAUSES_MOVED,
        absent: &LINKER_LOCK_PAUSES_ABSENT,
    };
}

fn pause_before_rerun(schedule: &[Duration], rerun: u32) -> Duration {
    let i = (rerun as usize).saturating_sub(1);
    schedule
        .get(i)
        .or_else(|| schedule.last())
        .copied()
        .unwrap_or_default()
}

/// The locked files as a comparable set (separators and case normalised, as Windows paths are).
fn locked_set(files: &[std::path::PathBuf]) -> BTreeSet<String> {
    files
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/").to_lowercase())
        .collect()
}

/// Runs one gate, rerunning it when the only evidence of failure is a Windows linker lock
/// (`LNK1104`), which is the AV scanner holding a freshly written test executable, not the code. A
/// locked file that exists is moved aside before each rerun after a short pause; when the linker
/// names no existing file there is nothing to move and the rerun waits out the longer `absent`
/// schedule instead.
///
/// A rerun counts against [`LINKER_LOCK_ATTEMPTS`] unless the attempt made progress: after a rebase
/// the whole workspace relinks and every attempt trips over different files, so a rerun whose set
/// of locked files differs from the previous attempt's is free. Reruns are capped at
/// [`LINKER_LOCK_MAX_RERUNS`] in any case.
fn run_gate_with_retry(
    spec: &GateSpec,
    cwd: &Path,
    pauses: &LinkerLockPauses,
    watch: &mut dyn FnMut(GateEvent),
) -> GateResult {
    let started = Instant::now();
    let mut r = run_gate_watched(spec, cwd, watch);
    // attempts that count against the limit, the first run included
    let mut counted = 1;
    let mut reruns = 0;
    let mut previous: Option<BTreeSet<String>> = None;
    let mut notes: Vec<String> = Vec::new();
    while !r.ok && reruns < LINKER_LOCK_MAX_RERUNS && linker_lock(&r.tail) {
        let named = locked_files(&r.tail);
        let now = locked_set(&named);
        // Progress needs names to compare: a message without any path says nothing about it.
        let progress = !now.is_empty() && previous.as_ref().is_some_and(|p| *p != now);
        // The limit only stops attempts without progress: a new set of files after the last counted
        // attempt still earns a free rerun, and only the cap on all reruns stops it then.
        if !progress && counted >= LINKER_LOCK_ATTEMPTS {
            break;
        }
        let exists = named.iter().any(|p| p.exists());
        reruns += 1;
        // let the scanner finish before touching anything
        let pause = pause_before_rerun(if exists { pauses.moved } else { pauses.absent }, reruns);
        thread::sleep(pause);
        let (moved, stuck) = move_locked_aside(&r.tail);
        let verdict = if progress {
            format!(
                "linker lock on {} other file(s); progress, rerun {reruns} (does not count)",
                now.len()
            )
        } else {
            counted += 1;
            let why = match &previous {
                None => "first linker lock".to_string(),
                Some(_) if now.is_empty() => "no file names to compare, no progress".to_string(),
                Some(_) => format!("same {} file(s) as the previous attempt, no progress", now.len()),
            };
            format!("{why}; rerun attempt {counted}/{LINKER_LOCK_ATTEMPTS} (counts)")
        };
        previous = Some(now);
        let what = if moved.is_empty() && stuck.is_empty() {
            let why = if named.is_empty() {
                "no file path in the linker message"
            } else {
                "the file does not exist yet"
            };
            format!("nothing to move aside ({why}); waiting {} s", pause.as_secs())
        } else {
            format!(
                "moved aside [{}]{}",
                moved.join(", "),
                if stuck.is_empty() {
                    String::new()
                } else {
                    format!("; still locked [{}]", stuck.join(", "))
                }
            )
        };
        notes.push(format!(
            "[klobuk] gate `{}` hit a linker lock ({LINKER_LOCK_MARKER}); {what}; {verdict}",
            spec.name,
        ));
        r = run_gate_watched(spec, cwd, watch);
    }
    if !r.ok && !notes.is_empty() && linker_lock(&r.tail) {
        let reason = if reruns >= LINKER_LOCK_MAX_RERUNS {
            format!("the cap of {LINKER_LOCK_MAX_RERUNS} reruns is used up")
        } else {
            format!("{LINKER_LOCK_ATTEMPTS} attempts failed on a linker lock without progress")
        };
        notes.push(format!("[klobuk] gate `{}` gives up: {reason}", spec.name));
    }
    if !notes.is_empty() {
        // the line about a kill must survive the cut: [`infra_stop`] reads why the gate stopped
        let prefix = kill_prefix(&r.name);
        let kill = r
            .tail
            .lines()
            .rfind(|l| l.starts_with(&prefix))
            .map(str::to_owned);
        r.tail = tail(&format!("{}\n{}", r.tail, notes.join("\n")));
        if let Some(kill) = kill.filter(|k| !r.tail.contains(k.as_str())) {
            r.tail = format!("{kill}\n{}", r.tail);
        }
        r.duration_ms = started.elapsed().as_millis() as u64;
    }
    r
}

/// Runs gates in order and stops at the first failure. The returned vector holds every gate that ran.
pub fn run_gates(specs: &[GateSpec], cwd: &Path) -> Vec<GateResult> {
    run_gates_with_pauses(specs, cwd, &LinkerLockPauses::DEFAULT)
}

/// [`run_gates`] with the linker-lock pause schedules injected (tests use millisecond pauses).
pub fn run_gates_with_pauses(specs: &[GateSpec], cwd: &Path, pauses: &LinkerLockPauses) -> Vec<GateResult> {
    run_gates_watched_with_pauses(specs, cwd, pauses, &mut |_| {})
}

/// [`run_gates`] that tells `watch` when each gate starts, the output it writes while it runs and its
/// result, so a caller can show the run before it is over.
pub fn run_gates_watched(
    specs: &[GateSpec],
    cwd: &Path,
    watch: &mut dyn FnMut(GateEvent),
) -> Vec<GateResult> {
    run_gates_watched_with_pauses(specs, cwd, &LinkerLockPauses::DEFAULT, watch)
}

/// [`run_gates_watched`] with the linker-lock pause schedules injected.
pub fn run_gates_watched_with_pauses(
    specs: &[GateSpec],
    cwd: &Path,
    pauses: &LinkerLockPauses,
    watch: &mut dyn FnMut(GateEvent),
) -> Vec<GateResult> {
    let mut results = Vec::new();
    for spec in specs {
        // nothing to watch: the gate does not start
        if let Some(reason) = &spec.skip {
            results.push(GateResult::skipped(&spec.name, reason));
            continue;
        }
        watch(GateEvent::Started(&spec.name));
        let r = run_gate_with_retry(spec, cwd, pauses, watch);
        watch(GateEvent::Finished(&r));
        let ok = r.ok;
        results.push(r);
        if !ok {
            break;
        }
    }
    results
}

/// The gates of `stage`, in config order, as specs for [`run_gates`]. A gate with `paths` that none
/// of the `changed` files matches is marked to be skipped, except in the `main` stage, which runs
/// every gate; with `changed` unknown (`None`) none is skipped.
pub fn stage_specs(gates: &[GateCfg], stage: GateWhen, changed: Option<&[String]>) -> Vec<GateSpec> {
    gates
        .iter()
        .filter(|g| g.runs_in(stage))
        .map(|g| GateSpec {
            name: g.name.clone(),
            cmd: g.cmd.clone(),
            timeout_s: g.timeout_s,
            shell: g.shell.clone(),
            slow_tests: g.slow_tests,
            slow_after_s: g.slow_after_s,
            skip: (stage != GateWhen::Main)
                .then(|| g.skip_reason(changed))
                .flatten(),
        })
        .collect()
}

/// The test binary of a failing test: the `Running ...` line of `cargo test`, or the binary id of
/// nextest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestBinary {
    /// `Running unittests <root> (...<exe>)`: `krate` is the directory name under `crates/` (the exe
    /// name without its hash, `_` read as `-`).
    Unit { krate: String },
    /// `Running tests/<file>.rs (...)`: the crate is not in the line, only the file.
    Integration { file: String },
    /// `Doc-tests <crate>`: a doc test has no module path to follow.
    Doc,
}

/// One failing test of a `cargo test` or nextest tail. `binary` is `None` when the tail does not say which
/// binary it ran in (the `Running` line was cut off).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedTest {
    pub name: String,
    pub binary: Option<TestBinary>,
}

/// A failing test that the branch did not touch, with the file it lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignTest {
    pub name: String,
    pub file: String,
}

/// The binary named by a `Running ...` or `Doc-tests ...` line. `Some(None)` is a line that starts a
/// run but that this reader cannot make sense of (an older cargo format): the binary is then unknown.
fn binary_of(line: &str) -> Option<Option<TestBinary>> {
    let t = line.trim_start();
    if t.starts_with("Doc-tests ") {
        return Some(Some(TestBinary::Doc));
    }
    let rest = t.strip_prefix("Running ")?;
    let Some((head, exe)) = rest.split_once(" (") else {
        return Some(None);
    };
    let head = head.replace('\\', "/");
    if head.starts_with("unittests ") {
        let exe = exe.trim_end_matches(')').replace('\\', "/");
        let file = exe.rsplit('/').next().unwrap_or("");
        let file = file.strip_suffix(".exe").unwrap_or(file);
        let krate = file.rsplit_once('-').map_or(file, |(name, _hash)| name);
        return Some(Some(TestBinary::Unit {
            krate: krate.replace('_', "-"),
        }));
    }
    Some(Some(TestBinary::Integration {
        file: head.trim().to_string(),
    }))
}

/// The tests a gate tail reports as failed, each once per binary, in the order first seen: the
/// status lines of nextest (`FAIL`, `TIMEOUT`, `ABORT`, ...), and the `---- <name> stdout ----`
/// headers and `failures:` lists of `cargo test`. The latter two count at the start of a line only:
/// nextest indents what a test printed, its libtest report included.
///
/// A name belongs to the nearest `Running` line above it. The gate output is stdout followed by
/// stderr and cargo prints `Running` on stderr, so a name with none above it takes the last binary
/// of the tail: without `--no-fail-fast` cargo stops at the first failing binary, which is the last
/// one that ran.
pub fn failed_tests(tail: &str) -> Vec<FailedTest> {
    let mut found: Vec<FailedTest> = Vec::new();
    let mut current: Option<TestBinary> = None;
    let mut last: Option<TestBinary> = None;
    let mut in_list = false;
    let mut listed = false;
    fn add(name: &str, binary: &Option<TestBinary>, found: &mut Vec<FailedTest>) {
        if name.is_empty() {
            return;
        }
        let same = |f: &&mut FailedTest| {
            f.name == name && (f.binary.is_none() || binary.is_none() || f.binary == *binary)
        };
        match found.iter_mut().find(same) {
            // seen before its binary was known (stdout comes first): a later sighting names it
            Some(f) => {
                if f.binary.is_none() {
                    f.binary = binary.clone();
                }
            }
            None => found.push(FailedTest {
                name: name.to_string(),
                binary: binary.clone(),
            }),
        }
    }
    for line in tail.lines() {
        let line = uncolored(line);
        let line = line.as_ref();
        if let Some((failed, binary, name)) = nextest_result(line) {
            in_list = false;
            let binary = Some(binary);
            if failed {
                add(name, &binary, &mut found);
            } else {
                found.retain(|f| f.name != name || f.binary != binary);
            }
            continue;
        }
        if let Some(binary) = binary_of(line) {
            current = binary;
            last = current.clone();
            in_list = false;
            continue;
        }
        let t = line.trim();
        if line.trim_end() == "failures:" {
            (in_list, listed) = (true, false);
            continue;
        }
        if in_list {
            if line.starts_with("    ") && !t.is_empty() {
                add(t, &current, &mut found);
                listed = true;
                continue;
            }
            if t.is_empty() && !listed {
                continue;
            }
            in_list = false;
        }
        if let Some(name) = line
            .trim_end()
            .strip_prefix("---- ")
            .and_then(|r| r.strip_suffix(" stdout ----"))
        {
            add(name.trim(), &current, &mut found);
        }
    }
    for f in &mut found {
        if f.binary.is_none() {
            f.binary = last.clone();
        }
    }
    found
}

/// The `Running` line that makes [`failed_tests`] read the names below it as belonging to `binary`.
fn running_line(binary: Option<&TestBinary>) -> String {
    match binary {
        Some(TestBinary::Unit { krate }) => {
            format!("     Running unittests src/lib.rs (target/debug/deps/{krate}-summary)")
        }
        Some(TestBinary::Integration { file }) => {
            format!("     Running {file} (target/debug/deps/summary)")
        }
        Some(TestBinary::Doc) => "   Doc-tests summary".to_string(),
        // a line this reader cannot place: the names below it stay without a binary
        None => "     Running unknown".to_string(),
    }
}

/// A short block for the end of a gate tail that lists the failing tests of `full`, when the cut
/// `cut` no longer tells the same story, and always after a nextest run: the Queue and Inbox views
/// read `failures:` lists, not status lines. The tail is the last [`TAIL_LINES`] lines of stdout followed
/// by stderr, and cargo writes a stderr line for every crate it builds and every binary it runs, so in
/// a workspace run the failures list is pushed out by the lines after it. The block is in the format
/// [`failed_tests`] reads: the `Running` line of the binary, `failures:`, the indented names.
///
/// At most [`SUMMARY_MAX_TESTS`] names are listed. A run with more failures than that ends in a line
/// that maps to no file, so it never counts as foreign: that many failures are not a flake.
fn failed_summary(full: &str, cut: &str) -> Option<String> {
    let all = failed_tests(full);
    let nextest = full
        .lines()
        .any(|l| matches!(nextest_result(&uncolored(l)), Some((true, ..))));
    if all.is_empty() || (!nextest && failed_tests(cut) == all) {
        return None;
    }
    let mut out = String::from(SUMMARY_HEADER);
    let mut group: Option<&Option<TestBinary>> = None;
    // one `Running` line per binary: nextest reports the binaries interleaved
    let mut listed: Vec<&FailedTest> = all.iter().take(SUMMARY_MAX_TESTS).collect();
    listed.sort_by_key(|t| all.iter().position(|first| first.binary == t.binary));
    for t in listed {
        if group != Some(&t.binary) {
            out.push_str(&format!("\n{}\nfailures:", running_line(t.binary.as_ref())));
            group = Some(&t.binary);
        }
        out.push_str(&format!("\n    {}", t.name));
    }
    if all.len() > SUMMARY_MAX_TESTS {
        out.push_str(&format!(
            "\n{}\nfailures:\n    ... and {} more",
            running_line(None),
            all.len() - SUMMARY_MAX_TESTS
        ));
    }
    Some(out)
}

/// The source file (relative to `repo`, `/` separators) that holds `test`, or `None` when it cannot
/// be told.
///
/// A unit test `a::b::tests::name` is looked up as `crates/<crate>/src/a/b/tests.rs`, then
/// `.../a/b/tests/mod.rs`, then the same for `a/b`, then `a`: the longest module prefix that is a
/// file wins, which is how an inline `mod tests` ends up in its parent's file. No such file means
/// no answer (a module declared in the crate root or through `#[path]` is not guessed at). An
/// integration test is `crates/*/tests/<file>`, and only when exactly one crate has that file.
pub fn test_source_file(repo: &Path, test: &FailedTest) -> Option<String> {
    let is_file = |rel: &str| repo.join(rel).is_file();
    match test.binary.as_ref()? {
        TestBinary::Doc => None,
        TestBinary::Unit { krate } => {
            let modules: Vec<&str> = test.name.split("::").collect();
            let modules = &modules[..modules.len() - 1];
            for len in (1..=modules.len()).rev() {
                let module = modules[..len].join("/");
                for candidate in [
                    format!("crates/{krate}/src/{module}.rs"),
                    format!("crates/{krate}/src/{module}/mod.rs"),
                ] {
                    if is_file(&candidate) {
                        return Some(candidate);
                    }
                }
            }
            None
        }
        TestBinary::Integration { file } => {
            let mut hits = std::fs::read_dir(repo.join("crates"))
                .ok()?
                .flatten()
                .filter(|c| c.path().join(file).is_file())
                .map(|c| format!("crates/{}/{file}", c.file_name().to_string_lossy()));
            let first = hits.next()?;
            hits.next().is_none().then_some(first)
        }
    }
}

/// The failing tests of a gate `tail` when every one of them lives in a file outside `changed` (the
/// branch's own diff, repo-relative with `/`). `None` when the tail names no test, or when any test
/// maps to a changed file or to no file at all: what cannot be placed counts as the branch's own.
pub fn foreign_tests(repo: &Path, tail: &str, changed: &[String]) -> Option<Vec<ForeignTest>> {
    let tests = failed_tests(tail);
    if tests.is_empty() {
        return None;
    }
    tests
        .into_iter()
        .map(|t| {
            let file = test_source_file(repo, &t).filter(|f| !changed.contains(f))?;
            Some(ForeignTest { name: t.name, file })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{build_for, locked_files, slow_test_line, start_error, SlowTests, SLOW_MAX_LISTED};
    use klobuk_core::GateSpec;
    use std::path::PathBuf;

    fn shell_spec(shell: Option<&str>, cmd: &[&str]) -> GateSpec {
        GateSpec {
            name: "ps".into(),
            cmd: cmd.iter().map(|s| s.to_string()).collect(),
            timeout_s: 30,
            shell: shell.map(str::to_owned),
            slow_tests: None,
            slow_after_s: None,
            skip: None,
        }
    }

    /// The program and arguments `build_for` produces, without starting anything.
    fn program_and_args(spec: &GateSpec, windows: bool) -> (String, Vec<String>) {
        let c = build_for(spec, windows).expect("a command");
        (
            c.get_program().to_string_lossy().into_owned(),
            c.get_args().map(|a| a.to_string_lossy().into_owned()).collect(),
        )
    }

    #[test]
    fn pwsh_and_powershell_start_powershell_on_windows_and_pwsh_elsewhere() {
        for shell in ["pwsh", "powershell"] {
            let spec = shell_spec(Some(shell), &["Write-Output", "hi"]);
            let args = ["-NoProfile", "-NonInteractive", "-Command", "Write-Output hi"];
            assert_eq!(
                program_and_args(&spec, true),
                ("powershell".into(), args.map(String::from).to_vec()),
                "{shell} on Windows"
            );
            assert_eq!(
                program_and_args(&spec, false),
                ("pwsh".into(), args.map(String::from).to_vec()),
                "{shell} elsewhere"
            );
        }
    }

    #[test]
    fn other_shells_and_plain_commands_do_not_depend_on_the_platform() {
        for windows in [true, false] {
            let sh = shell_spec(Some("bash"), &["echo", "hi"]);
            assert_eq!(
                program_and_args(&sh, windows),
                ("sh".into(), vec!["-c".into(), "echo hi".into()])
            );
            let plain = shell_spec(None, &["cargo", "test", "-q"]);
            assert_eq!(
                program_and_args(&plain, windows),
                ("cargo".into(), vec!["test".into(), "-q".into()])
            );
            let unknown = shell_spec(Some("zsh"), &["cargo", "fmt"]);
            assert_eq!(
                program_and_args(&unknown, windows),
                ("cargo".into(), vec!["fmt".into()])
            );
        }
        assert!(
            build_for(&shell_spec(None, &[]), true).is_none(),
            "empty cmd has nothing to start"
        );
    }

    #[test]
    fn a_missing_shell_program_is_named_with_the_setting_that_asked_for_it() {
        let e = std::io::Error::from(std::io::ErrorKind::NotFound);
        let msg = start_error(&shell_spec(Some("pwsh"), &["Write-Output", "hi"]), "pwsh", &e);
        assert!(msg.starts_with("cannot start `pwsh`: "), "{msg}");
        assert!(
            msg.contains("gate `ps` asked for it through `shell = \"pwsh\"`"),
            "{msg}"
        );
        assert!(
            !msg.contains("Write-Output"),
            "the gate command is not what is missing: {msg}"
        );
        // without a shell the message names the gate command, as before
        let msg = start_error(&shell_spec(None, &["python", "-c", "1"]), "python", &e);
        assert!(msg.starts_with("cannot start `python -c 1`: "), "{msg}");
        assert!(!msg.contains("shell ="), "{msg}");
    }

    #[test]
    fn reads_the_name_and_seconds_of_a_libtest_hang_warning() {
        assert_eq!(
            slow_test_line("test serve::loop_ends has been running for over 60 seconds"),
            Some(("serve::loop_ends", 60))
        );
        // Windows line ending and indentation
        assert_eq!(
            slow_test_line("  test a::b has been running for over 120 seconds\r"),
            Some(("a::b", 120))
        );
    }

    #[test]
    fn other_lines_are_not_hang_warnings() {
        for line in [
            "",
            "test a::b ... ok",
            "test a::b ... FAILED",
            "running 3 tests",
            "a::b has been running for over 60 seconds",
            "test  has been running for over 60 seconds",
            "test two words has been running for over 60 seconds",
            "test a::b has been running for over many seconds",
            "test a::b has been running for over 60 seconds, really",
        ] {
            assert_eq!(slow_test_line(line), None, "{line:?}");
        }
    }

    #[test]
    fn the_header_names_each_test_once_one_per_line() {
        let mut s = SlowTests::default();
        assert_eq!(s.header("test", "stopped"), None, "nothing slow, no header");
        for l in [
            "test b::two has been running for over 60 seconds",
            "test a::one has been running for over 60 seconds",
            "test b::two has been running for over 60 seconds",
        ] {
            s.feed(l);
        }
        assert_eq!(
            s.header("test", "stopped").unwrap(),
            "gate `test` stopped: 2 tests ran for more than 60 s:\nb::two\na::one"
        );
    }

    #[test]
    fn a_long_list_is_cut_with_a_count_of_the_rest() {
        let mut s = SlowTests::default();
        for i in 0..SLOW_MAX_LISTED + 7 {
            s.feed(&format!("test t{i} has been running for over 60 seconds"));
        }
        let h = s.header("test", "timed out after 9s").unwrap();
        assert!(h.starts_with(&format!(
            "gate `test` timed out after 9s: {} tests ran",
            SLOW_MAX_LISTED + 7
        )));
        assert_eq!(h.lines().count(), 1 + SLOW_MAX_LISTED + 1);
        assert!(h.ends_with("... and 7 more"), "{h}");
    }

    const EXE: &str = r"D:\work\app\target\debug\deps\app-0123456789abcdef.exe";

    fn only(line: &str) -> Vec<PathBuf> {
        locked_files(line)
    }

    /// The line as observed on a Polish Windows (asf-43 merge item, 2026-11-09), with an invented path.
    #[test]
    fn reads_the_path_from_a_polish_linker_line() {
        let line = r"LINK : fatal error LNK1104: nie można otworzyć pliku „D:\work\app\target\debug\deps\app-0123456789abcdef.exe”";
        assert_eq!(only(line), vec![PathBuf::from(EXE)]);
    }

    #[test]
    fn reads_the_path_from_an_english_linker_line() {
        let line = format!("LINK : fatal error LNK1104: cannot open file \"{EXE}\"");
        assert_eq!(only(&line), vec![PathBuf::from(EXE)]);
    }

    #[test]
    fn reads_the_path_whatever_quotes_the_locale_uses() {
        for (open, close) in [
            ("'", "'"),
            ("“", "”"),
            ("«", "»"),
            ("« ", " »"),
            ("「", "」"),
            ("„", "“"),
        ] {
            let line = format!("LINK : fatal error LNK1104: file {open}{EXE}{close}");
            assert_eq!(only(&line), vec![PathBuf::from(EXE)], "quotes {open}{close}");
        }
    }

    /// French has an apostrophe in the sentence before the path, which must not start the path.
    #[test]
    fn an_apostrophe_in_the_message_text_does_not_start_the_path() {
        let line = format!("LINK : fatal error LNK1104: impossible d'ouvrir le fichier «{EXE}»");
        assert_eq!(only(&line), vec![PathBuf::from(EXE)]);
    }

    #[test]
    fn keeps_spaces_and_apostrophes_inside_the_path() {
        let path = r"C:\Users\Jan O'Brien\My Projects\target\debug\deps\a-1.EXE";
        let line = format!("LINK : fatal error LNK1104: nie można otworzyć pliku „{path}”");
        assert_eq!(only(&line), vec![PathBuf::from(path)]);
    }

    #[test]
    fn forward_slashes_are_accepted() {
        let path = "D:/work/target/debug/deps/a-1.exe";
        let line = format!("LINK : fatal error LNK1104: cannot open file \"{path}\"");
        assert_eq!(only(&line), vec![PathBuf::from(path)]);
    }

    #[test]
    fn collects_one_path_per_linker_line_and_skips_other_lines() {
        let out = format!(
            "   Compiling x\nLINK : fatal error LNK1104: nie można otworzyć pliku „{EXE}”\nerror: other\n\
LINK : fatal error LNK1104: cannot open file \"{}\"\n{} is not an LNK line\n",
            r"D:\b\two.exe", r"D:\b\three.exe"
        );
        assert_eq!(
            only(&out),
            vec![PathBuf::from(EXE), PathBuf::from(r"D:\b\two.exe")]
        );
    }

    #[test]
    fn a_quoted_relative_path_still_counts() {
        let line = r#"LINK : fatal error LNK1104: cannot open file "target\debug\deps\a.exe""#;
        assert_eq!(only(line), vec![PathBuf::from(r"target\debug\deps\a.exe")]);
    }

    #[test]
    fn ignores_lines_without_a_path_to_an_exe() {
        assert!(only("LINK : fatal error LNK1104: cannot open file foo.exe").is_empty());
        assert!(only(r#"LINK : fatal error LNK1104: cannot open file "D:\x\y.rlib""#).is_empty());
        assert!(only("LINK : fatal error LNK1104").is_empty());
        assert!(only("").is_empty());
    }
}
