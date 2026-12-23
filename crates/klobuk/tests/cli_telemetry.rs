//! `klobuk serve --log-format`: the lines of the loop, in text and in JSON.

mod common;

use std::process::Output;

use common::Repo;
use klobuk_core::{IssueStore, NewEvent};
use serde_json::{json, Value};

const ONCE: [&str; 4] = ["serve", "--once", "--log-format", "json"];
const UNTIL_DONE: [&str; 6] = ["serve", "--until-done", "--max-ticks", "1", "--interval", "1"];

fn run(r: &Repo, args: &[&str]) -> Output {
    let out = r.klobuk().args(args).output().unwrap();
    assert!(
        out.status.success(),
        "exit {:?}: {}{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// Every line of stdout as the JSON object it must be, with a time, a level and a kind or a message;
/// nothing on stderr.
fn log_lines(r: &Repo, args: &[&str]) -> Vec<Value> {
    let out = run(r, args);
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("not json: {e}: {l}"));
            assert!(v.is_object(), "{l}");
            assert!(starts_with_time(v["time"].as_str().unwrap()), "{l}");
            assert!(
                matches!(v["level"].as_str(), Some("info" | "warn" | "error")),
                "{l}"
            );
            assert!(v["kind"].is_string() || v["message"].is_string(), "{l}");
            v
        })
        .collect()
}

/// `2026-01-15T14:03:07`, whatever follows.
fn starts_with_time(s: &str) -> bool {
    let shape = "0000-00-00T00:00:00";
    s.len() > shape.len()
        && shape.bytes().zip(s.bytes()).all(|(want, got)| match want {
            b'0' => got.is_ascii_digit(),
            c => got == c,
        })
}

fn append(r: &Repo, kind: &str, payload: Value) {
    r.store()
        .append_event(&NewEvent {
            kind: kind.into(),
            issue_id: Some("asf-1".parse().unwrap()),
            run_id: Some("run-1".into()),
            actor: Some("hook".into()),
            payload,
        })
        .unwrap();
}

fn events(lines: &[Value]) -> Vec<&Value> {
    lines.iter().filter(|v| v["kind"].is_string()).collect()
}

fn kinds(lines: &[Value]) -> Vec<&str> {
    lines.iter().filter_map(|v| v["kind"].as_str()).collect()
}

#[test]
fn the_first_start_leaves_the_history_out_and_a_restart_repeats_nothing() {
    let r = Repo::initialised();
    append(&r, "claim.taken", json!({ "worker": "asf-1" }));

    assert_eq!(kinds(&log_lines(&r, &ONCE)), Vec::<&str>::new());

    // written while no loop runs, as a hook or a command writes
    append(&r, "run.created", json!({ "attempt": 2, "runtime": "herdr" }));
    let lines = log_lines(&r, &ONCE);
    let seen = events(&lines);
    assert_eq!(kinds(&lines), ["run.created"], "{lines:?}");
    assert_eq!(seen[0]["issue"], "asf-1");
    assert_eq!(seen[0]["run"], "run-1");
    assert_eq!(seen[0]["level"], "info");
    assert_eq!(seen[0]["fields"], json!({ "attempt": 2, "runtime": "herdr" }));

    assert_eq!(kinds(&log_lines(&r, &ONCE)), Vec::<&str>::new());
}

#[test]
fn only_listed_fields_leave_and_an_unknown_kind_has_none() {
    let r = Repo::initialised();
    log_lines(&r, &ONCE);
    append(
        &r,
        "run.stop",
        json!({ "stop_hook_active": false, "last_assistant_message": "SECRET TEXT", "surprise": "SECRET TEXT" }),
    );
    append(&r, "made.up", json!({ "note": "SECRET TEXT", "attempt": 1 }));

    let lines = log_lines(&r, &ONCE);
    assert_eq!(kinds(&lines), ["run.stop", "made.up"], "{lines:?}");
    assert_eq!(lines[0]["fields"], json!({ "stop_hook_active": false }));
    assert_eq!(lines[1].get("fields"), None, "{lines:?}");
    assert_eq!(lines[1]["issue"], "asf-1");
    for l in &lines {
        assert!(!l.to_string().contains("SECRET"), "{l}");
    }
}

#[test]
fn a_new_database_is_followed_from_where_it_stands() {
    let r = Repo::initialised();
    log_lines(&r, &ONCE);
    append(&r, "made.up", json!({}));
    append(&r, "made.up", json!({}));
    log_lines(&r, &ONCE);

    // as a database made again leaves the cursor: past the newest event
    for name in ["factory.db", "factory.db-wal", "factory.db-shm"] {
        let _ = std::fs::remove_file(r.path().join(".factory").join(name));
    }
    let root = r.path().to_string_lossy().replace('\\', "/");
    r.store().init_repo(&root, "asf", "main").unwrap();
    append(&r, "made.up", json!({}));

    assert_eq!(kinds(&log_lines(&r, &ONCE)), Vec::<&str>::new());
    append(&r, "claim.taken", json!({ "worker": "asf-1" }));
    assert_eq!(kinds(&log_lines(&r, &ONCE)), ["claim.taken"]);
}

#[test]
fn the_messages_of_the_loop_are_lines_of_the_same_stream() {
    let r = Repo::initialised();
    let mut args = UNTIL_DONE.to_vec();
    args.extend(["--log-format", "json"]);
    let lines = log_lines(&r, &args);
    let messages: Vec<&str> = lines.iter().filter_map(|v| v["message"].as_str()).collect();
    assert!(
        messages.iter().any(|m| m.contains("every 1s")),
        "a message that goes to stderr as text: {messages:?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("serve stopped: all_done")),
        "the summary: {messages:?}"
    );
}

#[test]
fn text_is_the_default_and_each_of_its_lines_starts_with_the_time() {
    let r = Repo::initialised();
    log_lines(&r, &ONCE);
    append(&r, "made.up", json!({}));

    let out = run(&r, &UNTIL_DONE);
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stdout.contains("serve stopped: all_done"), "{stdout}");
    assert!(stderr.contains("every 1s"), "{stderr}");
    for line in stdout.lines().chain(stderr.lines()) {
        assert!(starts_with_time(line), "{line}");
        assert_eq!(&line[19..21], "Z ", "{line}");
    }
    assert!(!stdout.contains("made.up"), "events are for JSON only: {stdout}");
}

#[test]
fn a_loop_that_fails_says_so_in_its_format() {
    let r = Repo::initialised();
    std::fs::write(r.path().join(".factory/config.toml"), "not = [toml").unwrap();
    let out = r.klobuk().args(ONCE).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let line: Value = serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim()).unwrap();
    assert_eq!(line["level"], "error", "{line}");
    assert!(line["message"].as_str().unwrap().starts_with("error: "), "{line}");
}

#[test]
fn json_envelopes_and_json_lines_are_not_combined() {
    let r = Repo::initialised();
    let (code, error, message) = r.err(&ONCE);
    assert_eq!((code, error.as_str()), (2, "usage"), "{message}");
    assert_eq!(message, "--log-format json cannot be combined with --json");

    // an envelope stays an envelope: no time in front of it
    let report = r.ok(&["serve", "--once"]);
    assert!(report["promoted"].is_array(), "{report}");
}

#[test]
fn other_commands_print_what_they_printed() {
    let r = Repo::initialised();
    let out = r.klobuk().args(["issue", "show", "asf-9"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.starts_with("error: "), "{stderr}");
}

#[test]
fn what_a_tick_of_the_loop_writes_goes_out_before_it_ends() {
    let r = Repo::initialised();
    log_lines(&r, &ONCE);
    r.create_issue("Sweep the yard", &[]);
    log_lines(&r, &ONCE); // the creation; that tick also made the issue ready
    r.create_issue("Paint the fence", &[]);

    // without `--dispatch` a ready issue is a dead end, so the loop ends with `stuck` (exit 3)
    let mut args = UNTIL_DONE.to_vec();
    args.extend(["--log-format", "json"]);
    let out = r.klobuk().args(&args).output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(3), "{stdout}");
    let at = |part: &str| {
        let found = stdout.lines().position(|l| l.contains(part));
        found.unwrap_or_else(|| panic!("no {part}: {stdout}"))
    };
    assert!(
        at("\"kind\":\"issue.status\"") < at("serve stopped: stuck"),
        "{stdout}"
    );
    assert!(!stdout.contains("Paint the fence"), "a title stays in: {stdout}");
}

#[test]
fn a_tick_beside_a_running_loop_leaves_its_position_alone() {
    let r = Repo::initialised();
    log_lines(&r, &ONCE);
    append(&r, "made.up", json!({}));

    let lock = klobuk_store::serve_pulse::acquire_lock(r.path())
        .unwrap()
        .expect("nothing else runs here");
    assert_eq!(kinds(&log_lines(&r, &ONCE)), ["made.up"]);
    drop(lock);

    assert_eq!(
        kinds(&log_lines(&r, &ONCE)),
        ["made.up"],
        "still new for the output that owns the position"
    );
}
