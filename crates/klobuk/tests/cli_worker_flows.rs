//! What a run does today, seen from outside: one test for each whole flow, on the real program and
//! the fake runtime. Every step records the events, the run states, the comments, the merge queue and
//! the calls of the terminal (the messages to the agent among them), and the record has to stay as it
//! is in `tests/common/worker_flows/`. The tests say nothing about how the program is built inside, so
//! they hold across a change of its modules.
//!
//! `KLOBUK_BLESS=1` writes the records anew; read their diff before committing it.

mod common;
#[path = "common/record.rs"]
mod record;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{git, klobuk_at, Repo, ENV_PRIVATE_FILE};
use klobuk_core::*;
use klobuk_runtime::FakeRuntime;
use klobuk_store::SqliteStore;
use record::Recorder;
use serde_json::{json, Value};

/// How long a test waits for something to happen before it gives up. It only matters when the program
/// hangs; gates and other workers can load the machine for minutes.
const WAIT: Duration = Duration::from_secs(240);

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A `klobuk serve` loop; killed when dropped, so a failed test leaves none running.
struct Loop(Child);

impl Drop for Loop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct F {
    repo: Repo,
    issue: String,
    /// Outside the repository: the private file, the usage reading next to it and the gate scripts.
    home: tempfile::TempDir,
    rec: Recorder,
}

fn setup() -> F {
    let repo = Repo::initialised();
    let cfg = repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("runtime = \"herdr\"", "runtime = \"fake\"");
    std::fs::write(&cfg, s).unwrap();
    std::fs::create_dir_all(repo.path().join("src")).unwrap();
    std::fs::write(repo.path().join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "files"]);
    let issue = repo.create_issue(
        "add greeting",
        &["--ready", "--scope", "src/**", "--accept", "prints hello"],
    );
    let home = tempfile::Builder::new().prefix("klobuk-home-").tempdir().unwrap();
    let exe = PathBuf::from(repo.klobuk().get_program());
    let mut rec = Recorder::new(repo.path(), &exe, &[(home.path(), "<tmp>")]);
    rec.step("before");
    F {
        repo,
        issue,
        home,
        rec,
    }
}

impl F {
    /// A `klobuk` that a shell finds by its name, with a private file of this test's own.
    fn klobuk(&self, cwd: &Path) -> Command {
        let mut c = klobuk_at(cwd, self.repo.path());
        let bin = Path::new(c.get_program()).parent().unwrap().to_path_buf();
        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(bin).chain(std::env::split_paths(&path));
        c.env("PATH", std::env::join_paths(dirs).unwrap());
        c.env(ENV_PRIVATE_FILE, self.home.path().join("private.toml"));
        // a loop with telemetry on hands these to its gates, and so to this test
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().to_ascii_uppercase().starts_with("OTEL_") {
                c.env_remove(name);
            }
        }
        c
    }

    /// `klobuk <args> --json`: the envelope it printed.
    fn run(&self, args: &[&str]) -> Value {
        let out = self
            .klobuk(self.repo.path())
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("`{args:?}` printed no JSON: {e}"))
    }

    fn ok(&self, args: &[&str]) -> Value {
        let v = self.run(args);
        assert_eq!(v["ok"], true, "`{args:?}`: {v}");
        v["result"].clone()
    }

    /// One tick of the loop, its gates run inside the call.
    fn tick(&mut self, what: &str) {
        self.ok(&["serve", "--once"]);
        self.rec.step(what);
    }

    fn serve(&self, interval: u64) -> Loop {
        Loop(
            self.klobuk(self.repo.path())
                .args(["serve", "--json", "--interval", &interval.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    /// The ticks `l` has finished, as its pulse says.
    fn ticks(&self, l: &Loop) -> u64 {
        let pulse = std::fs::read_to_string(self.repo.path().join(".factory/runs/serve.json"));
        pulse
            .ok()
            .and_then(|p| serde_json::from_str::<Value>(&p).ok())
            .filter(|p| p["pid"] == l.0.id())
            .and_then(|p| p["ticks"].as_u64())
            .unwrap_or(0)
    }

    /// Waits for two more ticks, so the one that was running is over.
    fn settle(&self, l: &Loop) {
        let at = self.ticks(l);
        until("two more ticks of the loop", || self.ticks(l) >= at + 2);
    }

    /// The loop is restarted: one that makes a tick and is killed, then another that does the same.
    fn restart(&mut self) {
        for what in ["a loop, killed after its first tick", "the loop started again"] {
            let l = self.serve(600);
            until("the first tick of the loop", || self.ticks(&l) >= 1);
            drop(l);
            self.rec.step(what);
        }
    }

    fn store(&self) -> SqliteStore {
        self.repo.store()
    }

    fn fake(&self) -> FakeRuntime {
        FakeRuntime::new(self.repo.path().join(".factory/fake-runtime.json"))
    }

    fn worker(&self) -> Run {
        self.store()
            .runs(Some(&self.issue.parse().unwrap()), false)
            .unwrap()
            .pop()
            .expect("the issue has a run")
    }

    fn wt(&self) -> PathBuf {
        self.repo.path().join(".worktrees").join(&self.issue)
    }

    fn run_file(&self, name: &str) -> PathBuf {
        self.wt().join(".factory/runs").join(&self.issue).join(name)
    }

    fn note_file(&mut self, path: &Path, title: &str) {
        let text = std::fs::read_to_string(path).unwrap_or_else(|_| panic!("no {title}"));
        self.rec.note(title, &text);
    }

    fn start(&mut self) {
        self.ok(&["run", "start", &self.issue]);
        self.rec.step("run start");
    }

    /// The worker's side: commit `rel`, write the report, run `issue finish`.
    fn finish(&mut self, rel: &str) {
        let wt = self.wt();
        std::fs::write(wt.join(rel), "pub fn hello() {}\n").unwrap();
        git(&wt, &["add", rel]);
        git(&wt, &["commit", "-q", "-m", &format!("feat: add {rel}")]);
        let report = self.run_file("report.md");
        std::fs::write(&report, "# done\n").unwrap();
        let issue = &self.issue;
        let report = report.to_str().unwrap();
        self.ok(&["--lane", issue, "issue", "finish", issue, "--report", report]);
        self.rec.step("the worker finishes");
    }

    /// What the agent reports and its pane shows from now on.
    fn agent_shows(&self, state: &str, screen: &str) {
        self.fake()
            .script(json!({ "info": [{ "state": state }], "screen": screen }))
            .unwrap();
    }

    /// The worker's `AskUserQuestion`, held by its hook; a minute of the hook's wait lasts `minute_ms`.
    fn ask(&mut self, questions: &[(&str, [&str; 2])], minute_ms: &str) -> Child {
        let questions: Vec<Value> = questions
            .iter()
            .map(|(q, [a, b])| {
                json!({ "question": q, "header": "Choice", "multiSelect": false,
                        "options": [{ "label": a, "description": "a" }, { "label": b, "description": "b" }] })
            })
            .collect();
        let call = json!({
            "session_id": "s", "transcript_path": "none.jsonl", "hook_event_name": "PreToolUse",
            "tool_name": "AskUserQuestion", "tool_use_id": "t1",
            "tool_input": { "questions": questions }
        });
        let mut child = self
            .klobuk(&self.wt())
            .args(["hook", "pre-tool"])
            .env("KLOBUK_RUN", self.worker().id)
            .env("KLOBUK_TEST_MINUTE_MS", minute_ms)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = call.to_string();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child
    }

    /// Waits for the hook to hold its questions: the run waits for the owner.
    fn waits_for_the_owner(&mut self) {
        // the last thing the hook writes before it starts to wait
        until("the run to wait", || {
            let run = self.worker().id;
            self.store()
                .last_run_event(&run, "run.owner_wait")
                .unwrap()
                .is_some()
        });
        self.rec.step("the hook holds the question");
    }

    /// The owner answers the `nth` question of the issue. No step is recorded here: a waiting hook
    /// takes the last answer up at once, so the caller records when nobody else is writing.
    fn answer(&mut self, nth: usize, body: &str) {
        let q = self
            .store()
            .comments(&self.issue.parse().unwrap())
            .unwrap()
            .into_iter()
            .filter(|c| c.kind == CommentType::Question)
            .nth(nth)
            .expect("the recorded question");
        let (id, issue) = (q.id.to_string(), &self.issue);
        self.ok(&[
            "--lane",
            "human",
            "issue",
            "comment",
            issue,
            "--type",
            "ANSWER",
            "--reply-to",
            &id,
            "--body",
            body,
        ]);
    }

    /// What the hook told the worker, once it has ended.
    fn hook_ends(&mut self, mut child: Child) {
        until("the hook to end", || child.try_wait().unwrap().is_some());
        let out = child.wait_with_output().unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).expect("a JSON decision");
        self.rec.note("the hook answers", &format!("{v:#}"));
        self.rec.step("the hook has ended");
    }

    /// Appends to the config and commits it, as the loop wants a clean main.
    fn config(&mut self, edit: impl FnOnce(String) -> String) {
        let cfg = self.repo.path().join(".factory/config.toml");
        let s = std::fs::read_to_string(&cfg).unwrap();
        std::fs::write(&cfg, edit(s)).unwrap();
        git(self.repo.path(), &["add", ".factory/config.toml"]);
        git(self.repo.path(), &["commit", "-q", "-m", "config"]);
    }

    #[track_caller]
    fn check(&self, name: &str) {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/common/worker_flows");
        self.rec.check(&dir, name);
    }
}

// ---- a plain run to the end ----------------------------------------------------------------------

#[test]
fn a_plain_run_goes_from_start_to_done() {
    let mut f = setup();
    f.start();
    let brief = f.run_file("brief.md");
    let settings = f.run_file("settings.json");
    let local = f.wt().join("CLAUDE.local.md");
    f.note_file(&brief, "brief.md");
    f.note_file(&settings, "settings.json");
    f.note_file(&local, "CLAUDE.local.md");
    f.finish("src/greet.rs");
    f.tick("the loop verifies and merges");
    f.tick("nothing is left");
    f.check("plain_run");
}

/// A gate that says it has started and waits for its release.
const HOLD: &str = "import os, sys, time\n\
    d, name = sys.argv[1], sys.argv[2]\n\
    open(d + '/' + name + '.started', 'a').write('x\\n')\n\
    t = time.time()\n\
    while not os.path.exists(d + '/' + name + '.release') and time.time() - t < 600:\n\
    \x20   time.sleep(0.05)\n\
    open(d + '/' + name + '.ended', 'a').write('x\\n')\n";

#[test]
fn a_plain_run_survives_a_restart_of_the_loop_during_both_gate_runs() {
    let mut f = setup();
    let dir = f.home.path().to_str().unwrap().replace('\\', "/");
    std::fs::write(f.home.path().join("hold.py"), HOLD).unwrap();
    f.config(|s| {
        let gate = |name: &str| {
            format!(
                "\n[[gate]]\nname = \"{name}\"\ncmd = ['python', '{dir}/hold.py', '{dir}', '{name}']\n\
                 when = [\"{name}\"]\n"
            )
        };
        s + &gate("verify") + &gate("merge")
    });
    let lines = |f: &F, file: &str| {
        std::fs::read_to_string(f.home.path().join(file)).map_or(0, |s| s.lines().count())
    };
    let release = |f: &F, name: &str| {
        std::fs::write(f.home.path().join(format!("{name}.release")), "").unwrap();
    };
    f.start();
    f.finish("src/greet.rs");

    let l = f.serve(600);
    until("the verification gate", || {
        lines(&f, "verify.started") == 1 && f.ticks(&l) >= 1
    });
    drop(l);
    f.rec.step("a loop, killed while the verification gate runs");
    release(&f, "verify");
    // the gate outlives its loop and holds the worktree until it ends
    until("the orphaned gate to end", || lines(&f, "verify.ended") >= 1);

    let l = f.serve(1);
    until("the merge gate", || lines(&f, "merge.started") == 1);
    f.settle(&l);
    drop(l);
    f.rec
        .step_of_a_running_loop("a loop verifies again, and is killed while the merge gate runs");
    release(&f, "merge");
    until("the orphaned gate to end", || lines(&f, "merge.ended") >= 1);

    let l = f.serve(1);
    until("the merge", || {
        f.store()
            .merge_queue()
            .unwrap()
            .iter()
            .all(|m| m.state == MergeState::Merged)
    });
    f.settle(&l);
    drop(l);
    f.rec
        .step_of_a_running_loop("a loop queues the item again and merges it");
    // each gate was started by the loop that was killed and again by the one after it
    assert_eq!((lines(&f, "verify.started"), lines(&f, "merge.started")), (2, 2));
    f.check("plain_run_restarted");
}

// ---- a question and its answer ---------------------------------------------------------------------

const COLOUR: (&str, [&str; 2]) = ("Which colour?", ["Blue", "Green"]);
const SIZE: (&str, [&str; 2]) = ("Which size?", ["Small", "Large"]);

#[test]
fn a_question_is_answered_while_the_hook_waits() {
    let mut f = setup();
    f.start();
    let hook = f.ask(&[COLOUR], "60000");
    f.waits_for_the_owner();
    f.tick("the loop while the run waits");
    f.answer(0, "Blue");
    f.hook_ends(hook);
    f.tick("the loop after the answer");
    f.check("question");
}

#[test]
fn a_question_stays_held_across_a_restart_of_the_loop() {
    let mut f = setup();
    f.start();
    let hook = f.ask(&[COLOUR], "60000");
    f.waits_for_the_owner();
    f.restart();
    f.answer(0, "Blue");
    f.hook_ends(hook);
    f.tick("the loop after the answer");
    f.check("question_restarted");
}

#[test]
fn an_answer_given_while_the_loop_is_down_is_typed_by_the_next_one() {
    let mut f = setup();
    f.start();
    // the hook gives up after 60 "minutes" of 10 ms each and ends the turn of the worker
    let hook = f.ask(&[COLOUR], "10");
    f.hook_ends(hook);
    f.agent_shows("working", "");
    f.tick("the worker still works");
    f.restart();
    f.answer(0, "Blue");
    f.rec.step("the owner answers");
    f.agent_shows("idle", "");
    f.restart();
    f.tick("nothing is typed twice");
    f.check("question_after_the_wait_restarted");
}

#[test]
fn two_questions_at_once_are_answered_one_after_the_other() {
    let mut f = setup();
    f.start();
    let hook = f.ask(&[COLOUR, SIZE], "60000");
    f.waits_for_the_owner();
    f.answer(0, "Blue");
    f.rec.step("the owner answers the first question");
    f.tick("one question is still open");
    f.answer(1, "Small");
    f.hook_ends(hook);
    f.tick("the loop after both answers");
    f.check("two_questions");
}

#[test]
fn two_questions_survive_a_restart_between_their_answers() {
    let mut f = setup();
    f.start();
    let hook = f.ask(&[COLOUR, SIZE], "60000");
    f.waits_for_the_owner();
    f.answer(0, "Blue");
    f.rec.step("the owner answers the first question");
    f.restart();
    f.answer(1, "Small");
    f.hook_ends(hook);
    f.tick("the loop after both answers");
    f.check("two_questions_restarted");
}

// ---- a SCOPE request -------------------------------------------------------------------------------

const SCOPE: (&str, [&str; 2]) = (
    "SCOPE: Cargo.toml because the greeting needs a new dependency",
    ["Grant Cargo.toml", "Refuse"],
);

#[test]
fn a_granted_scope_request_widens_the_file_scope() {
    let mut f = setup();
    f.start();
    let hook = f.ask(&[SCOPE], "60000");
    f.waits_for_the_owner();
    f.tick("the loop while the run waits");
    f.answer(0, "Grant Cargo.toml");
    f.hook_ends(hook);
    f.tick("the loop after the answer");
    f.check("scope");
}

#[test]
fn a_scope_request_granted_while_the_loop_is_down_reaches_the_worker() {
    let mut f = setup();
    f.start();
    let hook = f.ask(&[SCOPE], "10");
    f.hook_ends(hook);
    f.restart();
    f.answer(0, "Grant Cargo.toml");
    f.rec.step("the owner answers");
    f.agent_shows("idle", "");
    f.restart();
    f.check("scope_restarted");
}

// ---- a failed gate and the send-back ---------------------------------------------------------------

/// A repository whose verification gate passes once `src/fixed.rs` exists.
fn with_a_gate() -> F {
    let mut f = setup();
    f.config(|s| {
        s + "\n[[gate]]\nname = \"needs-fix\"\ncmd = [\"python\", \"-c\", \"import os, sys; print('fix missing'); sys.exit(0 if os.path.exists('src/fixed.rs') else 2)\"]\n"
    });
    f
}

fn gate_send_back(restart: bool) -> F {
    let mut f = with_a_gate();
    f.start();
    f.finish("src/greet.rs");
    f.tick("the gate fails and the work goes back");
    let gate = f.run_file("gate-1.md");
    f.note_file(&gate, "gate-1.md");
    if restart {
        f.restart();
    }
    f.finish("src/fixed.rs");
    f.tick("the loop verifies and merges");
    f
}

#[test]
fn a_failed_gate_goes_back_to_the_worker_and_the_fix_is_merged() {
    gate_send_back(false).check("gate_send_back");
}

#[test]
fn a_sent_back_worker_is_left_alone_by_a_restarted_loop() {
    gate_send_back(true).check("gate_send_back_restarted");
}

// ---- review changes --------------------------------------------------------------------------------

/// The reviewer of the round in progress posts its verdict.
fn verdict(f: &mut F, body: &str) {
    let issue = f.issue.parse().unwrap();
    let review = f
        .store()
        .list_issues(&IssueFilter {
            kind: Some(IssueType::Review),
            parent: Some(issue),
            ..IssueFilter::default()
        })
        .unwrap()
        .pop()
        .expect("a review issue")
        .id
        .to_string();
    let issue = f.issue.clone();
    f.ok(&[
        "--lane", &review, "issue", "comment", &issue, "--type", "DECISION", "--to", "human", "--body", body,
    ]);
    f.rec.step("the reviewer decides");
}

fn review_changes(restart: bool) -> F {
    let mut f = setup();
    f.config(|s| {
        let on = s.replacen("[review]\nrequired = false", "[review]\nrequired = true", 1);
        assert_ne!(on, s, "the config template has the review switch");
        on
    });
    f.start();
    f.finish("src/greet.rs");
    f.tick("the loop verifies and starts a reviewer");
    if restart {
        f.restart();
    }
    verdict(&mut f, "changes:\n- src/greet.rs: hello() says nothing");
    f.tick("the findings go to the worker");
    let review = f.run_file("review-1.md");
    f.note_file(&review, "review-1.md");
    if restart {
        f.restart();
    }
    f.finish("src/said.rs");
    f.tick("the second review round");
    verdict(&mut f, "approve");
    f.tick("the loop merges");
    f
}

#[test]
fn review_changes_go_back_to_the_worker_and_the_next_round_approves() {
    review_changes(false).check("review_changes");
}

#[test]
fn a_review_goes_on_across_restarts_of_the_loop() {
    review_changes(true).check("review_changes_restarted");
}

// ---- a usage limit and a reset by hand ---------------------------------------------------------------

/// The pane Claude Code leaves after a turn that ended on `line`, with an empty input box.
fn pane_after(line: &str) -> String {
    format!(
        "> Start asf-1: read .factory/runs/asf-1/brief.md and follow it.\n\n  ⎿  {line}\n\n\
         ╭────────────────────────────────╮\n│ >                              │\n╰────────────────────────────────╯\n  ? for shortcuts"
    )
}

/// The owner reset the limits: a later reading of the same window says it is nearly unused.
fn reset_by_hand(f: &F) {
    let path = f.home.path().join("limits.json");
    let mut reading: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let window = &mut reading["five_hour"];
    window["used_percentage"] = json!(5.0);
    window["observed_at"] = json!(window["observed_at"].as_i64().unwrap() + 600);
    std::fs::write(&path, reading.to_string()).unwrap();
}

fn usage_limit(restart: bool) -> F {
    let mut f = setup();
    f.start();
    // a line that names no reset time: with one, the pause would depend on the time of day of the test
    f.agent_shows("idle", &pane_after("You've hit your session limit"));
    f.tick("the loop sees the limit message");
    f.tick("paused");
    if restart {
        f.restart();
    }
    reset_by_hand(&f);
    f.tick("the loop sees the reset");
    f.tick("the message is still on the pane");
    f
}

#[test]
fn a_usage_limit_pauses_the_run_until_the_limits_are_reset_by_hand() {
    usage_limit(false).check("usage_limit");
}

#[test]
fn a_usage_limit_pause_survives_a_restart_of_the_loop() {
    usage_limit(true).check("usage_limit_restarted");
}

// ---- a server error of the API -----------------------------------------------------------------------

/// Lets the wait before the resend run out without sleeping: the newest API event again, due long ago.
fn wait_is_over(f: &mut F) {
    let run = f.worker();
    let store = f.store();
    let last = store
        .last_run_event(&run.id, "run.api_error")
        .unwrap()
        .expect("an API error on record");
    let mut payload = last.payload;
    payload["due_at"] = "2000-01-01T00:00:00Z".into();
    store
        .append_event(&NewEvent {
            kind: last.kind,
            issue_id: last.issue_id,
            run_id: last.run_id,
            actor: last.actor,
            payload,
        })
        .unwrap();
    drop(store);
    f.rec.step("the wait is over (the test dates it back)");
}

fn server_error(restart: bool) -> F {
    let mut f = setup();
    f.start();
    f.agent_shows("idle", &pane_after("API Error: 529 overloaded_error"));
    f.tick("the loop sees the error");
    f.tick("still waiting");
    if restart {
        f.restart();
    }
    wait_is_over(&mut f);
    f.tick("the turn is sent again");
    f
}

#[test]
fn a_server_error_of_the_api_is_answered_with_a_resend_after_a_wait() {
    server_error(false).check("server_error");
}

#[test]
fn the_wait_after_a_server_error_survives_a_restart_of_the_loop() {
    server_error(true).check("server_error_restarted");
}

// ---- an agent that does not start --------------------------------------------------------------------

fn no_start(restart: bool) -> F {
    let mut f = setup();
    f.config(|s| {
        let short = s.replace("auto_trust = true", "start_timeout_ms = 1\nauto_trust = true");
        assert_ne!(short, s, "the config template has the trust switch");
        short
    });
    f.fake()
        .script(json!({ "start_agent": [{ "error": "timeout" }, { "error": "timeout" }] }))
        .unwrap();
    let answer = f.run(&["run", "start", &f.issue]);
    f.rec.note("run start answers", &format!("{answer:#}"));
    f.rec.step("run start");
    f.tick("the loop leaves it for the owner");
    if restart {
        f.restart();
    }
    f
}

#[test]
fn an_agent_that_does_not_start_is_tried_twice_and_left_blocked() {
    no_start(false).check("no_start");
}

#[test]
fn a_run_that_never_started_stays_blocked_across_a_restart_of_the_loop() {
    no_start(true).check("no_start_restarted");
}

#[test]
fn a_loop_killed_while_it_starts_an_agent_leaves_the_run_starting() {
    let mut f = setup();
    f.config(|s| {
        let long = s.replace("start_timeout_ms = 180000", "start_timeout_ms = 600000");
        let long = if long == s {
            s.replace(
                "auto_trust = true",
                "start_timeout_ms = 600000\nauto_trust = true",
            )
        } else {
            long
        };
        assert_ne!(long, s, "the config template has a place for the start window");
        long
    });
    // the shell of the pane is never ready, so the start is still going on when the loop dies
    f.fake()
        .script(json!({ "start_agent": vec![json!({ "error": "pane_busy" }); 5_000] }))
        .unwrap();
    let l = Loop(
        f.klobuk(f.repo.path())
            .args(["serve", "--json", "--dispatch", "--interval", "600"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    until("the loop to ask for the agent", || {
        f.fake().log().iter().any(|e| e.op == "start_agent")
    });
    drop(l);
    f.rec
        .step("a loop that dispatches, killed while it starts the agent");
    f.ok(&["serve", "--once", "--dispatch"]);
    f.rec.step("one tick of a new loop");
    f.restart();
    f.check("no_start_loop_killed");
}

// ---- a pane that disappears --------------------------------------------------------------------------

/// Closes the worker's workspace behind the program's back.
fn lose_the_pane(f: &mut F) {
    let workspace = f.worker().workspace_id.expect("the worker has a workspace");
    f.fake().close_workspace(&workspace).unwrap();
    f.rec.skip_calls();
}

#[test]
fn a_pane_that_disappears_fails_the_run_and_frees_the_issue() {
    let mut f = setup();
    f.start();
    f.tick("the loop while the worker works");
    lose_the_pane(&mut f);
    f.tick("the pane is gone");
    f.tick("nothing more happens");
    f.check("lost_pane");
}

#[test]
fn a_pane_that_disappears_while_the_loop_is_down_is_noticed_by_the_next_one() {
    let mut f = setup();
    f.start();
    f.restart();
    lose_the_pane(&mut f);
    f.restart();
    f.check("lost_pane_restarted");
}
