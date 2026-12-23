mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::Repo;
use klobuk_core::redact::redact_home_paths;
use klobuk_core::*;
use klobuk_store::SqliteStore;

/// Runs `klobuk hook <event>` with stdin JSON and env, from `cwd`. Returns (exit code, stdout, stderr).
fn hook(cwd: &Path, event: &str, env: &[(&str, &str)], stdin: &serde_json::Value) -> (i32, String, String) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_klobuk"));
    c.args(["hook", event])
        .current_dir(cwd)
        .env_remove("KLOBUK_RUN")
        .env_remove("KLOBUK_ISSUE")
        // the usage reading lives next to the private file: never the real user's
        .env(common::ENV_PRIVATE_FILE, cwd.join("no-private-file.toml"))
        // a hook that waits for an answer gives up in seconds, not after `question_wait_minutes`
        .env("KLOBUK_TEST_MINUTE_MS", "100")
        .env("PATH", path_with_klobuk());
    for (k, v) in env {
        c.env(k, v);
    }
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    )
}

/// `PATH` with the directory of the tested binary first, so hook messages say the bare `klobuk`.
fn path_with_klobuk() -> std::ffi::OsString {
    let bin = Path::new(env!("CARGO_BIN_EXE_klobuk"))
        .parent()
        .unwrap()
        .to_path_buf();
    let old = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&old))).unwrap()
}

struct Fixture {
    repo: Repo,
    issue: IssueId,
    run_id: String,
    wt: PathBuf,
}

/// Issue `asf-1` with scope `src/**`, claimed, with a worktree and a `starting` run.
fn fixture(config_replace: Option<(&str, &str)>) -> Fixture {
    let repo = Repo::initialised();
    if let Some((from, to)) = config_replace {
        let cfg = repo.path().join(".factory/config.toml");
        let s = std::fs::read_to_string(&cfg).unwrap();
        assert!(s.contains(from), "config template lacks {from}");
        std::fs::write(&cfg, s.replace(from, to)).unwrap();
    }
    let id = repo.create_issue("scoped", &["--ready", "--scope", "src/**"]);
    repo.ok(&["--lane", &id, "issue", "claim", &id]);
    let wt = repo.worktree(&id);
    std::fs::create_dir_all(wt.join("src")).unwrap();
    let store = SqliteStore::open(&repo.path().join(".factory/factory.db")).unwrap();
    let run = store
        .create_run(&NewRun {
            issue_id: id.parse().unwrap(),
            runtime: "fake".into(),
            worktree: format!(".worktrees/{id}"),
            branch: format!("feat/{id}"),
            base_sha: "base".into(),
            budget_usd: Some(1.0),
        })
        .unwrap();
    store
        .update_run(
            &run.id,
            &RunPatch {
                state: Some(RunState::Working),
                ..RunPatch::default()
            },
        )
        .unwrap();
    Fixture {
        repo,
        issue: id.parse().unwrap(),
        run_id: run.id,
        wt,
    }
}

fn store(f: &Fixture) -> SqliteStore {
    SqliteStore::open(&f.repo.path().join(".factory/factory.db")).unwrap()
}

fn pre_tool(file: &Path, tool: &str) -> serde_json::Value {
    serde_json::json!({
        "session_id": "sess-1",
        "transcript_path": "C:/x/sess-1.jsonl",
        "cwd": "D:/x",
        "permission_mode": "acceptEdits",
        "hook_event_name": "PreToolUse",
        "tool_name": tool,
        "tool_input": { "file_path": file.to_string_lossy(), "content": "x" },
        "tool_use_id": "toolu_1"
    })
}

#[test]
fn pre_tool_denies_outside_scope_with_json_decision() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let (code, out, _) = hook(
        &f.wt,
        "pre-tool",
        &env,
        &pre_tool(&f.wt.join("Cargo.toml"), "Write"),
    );
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).expect("json decision");
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
    let reason = v["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    // the reason quotes the klobuk binary by its full path: never print it
    assert!(
        reason.contains("Cargo.toml") && reason.contains("src/**"),
        "the reason does not name Cargo.toml and the scope src/**"
    );
    let kinds: Vec<String> = store(&f)
        .events_since(0, 100)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(kinds.contains(&"hook.denied".to_string()), "{kinds:?}");
}

#[test]
fn pre_tool_deny_text_names_the_scope_request_command() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let (_, out, _) = hook(
        &f.wt,
        "pre-tool",
        &env,
        &pre_tool(&f.wt.join("Cargo.toml"), "Write"),
    );
    let v: serde_json::Value = serde_json::from_str(&out).expect("json decision");
    let reason = v["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    // the reason quotes the klobuk binary by its full path: never print it
    for part in [
        "AskUserQuestion",
        "`SCOPE: <path> because <reason>`",
        "`Grant <path>`",
        "in your scope when the dialog returns",
    ] {
        assert!(
            reason.contains(part),
            "the reason does not point to the dialog: {part}"
        );
    }
    assert!(!reason.contains("issue comment"), "no record by hand");
    assert!(
        !reason.contains("BLOCKER"),
        "the scope request replaces the old BLOCKER advice"
    );
}

#[test]
fn pre_tool_allows_in_scope_and_ignores_other_tools() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let (code, out, _) = hook(
        &f.wt,
        "pre-tool",
        &env,
        &pre_tool(&f.wt.join("src").join("x.rs"), "Edit"),
    );
    assert_eq!((code, out.as_str()), (0, ""));
    // Read is not scope-checked
    let (code, out, _) = hook(
        &f.wt,
        "pre-tool",
        &env,
        &pre_tool(&f.wt.join("Cargo.toml"), "Read"),
    );
    assert_eq!((code, out.as_str()), (0, ""));
}

#[test]
fn pre_tool_denies_outside_worktree_even_if_glob_matches() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let outside = f.repo.path().join("src").join("x.rs");
    let (code, out, _) = hook(&f.wt, "pre-tool", &env, &pre_tool(&outside, "Write"));
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(v["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap()
        .contains("worktree"));
}

#[test]
fn pre_tool_resolves_run_from_issue_env_and_is_noop_without_context() {
    let f = fixture(None);
    let env = [("KLOBUK_ISSUE", f.issue.as_str())];
    let (code, out, _) = hook(
        &f.wt,
        "pre-tool",
        &env,
        &pre_tool(&f.wt.join("Cargo.toml"), "Write"),
    );
    assert_eq!(code, 0);
    assert!(out.contains("deny"));
    let (code, out, err) = hook(
        &f.wt,
        "pre-tool",
        &[],
        &pre_tool(&f.wt.join("Cargo.toml"), "Write"),
    );
    assert_eq!(
        (code, out.as_str()),
        (0, ""),
        "no run context: never block Claude"
    );
    assert!(err.is_empty() || err.contains("no run"), "{err}");
}

#[test]
fn post_tool_counts_calls_records_session_and_trips_max_tool_calls() {
    let f = fixture(Some(("max_tool_calls = 1000", "max_tool_calls = 2")));
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let payload = serde_json::json!({
        "session_id": "sess-9", "transcript_path": "C:/t/sess-9.jsonl", "hook_event_name": "PostToolUse",
        "tool_name": "Bash", "tool_input": {"command": "ls"}, "tool_response": {"stdout": ""}, "tool_use_id": "t", "duration_ms": 3
    });
    for _ in 0..2 {
        let (code, out, _) = hook(&f.wt, "post-tool", &env, &payload);
        assert_eq!((code, out.as_str()), (0, ""));
    }
    let run = store(&f).get_run(&f.run_id).unwrap().unwrap();
    assert_eq!(run.tool_calls, 2);
    assert_eq!(run.claude_session_id.as_deref(), Some("sess-9"));
    assert_eq!(run.transcript_path.as_deref(), Some("C:/t/sess-9.jsonl"));
    assert!(run.last_seen_at.is_some());
    assert_eq!(run.state, RunState::Working);

    let (code, out, _) = hook(&f.wt, "post-tool", &env, &payload);
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).expect("block decision when over the cap");
    assert_eq!(v["decision"], "block");
    let run = store(&f).get_run(&f.run_id).unwrap().unwrap();
    assert_eq!(run.tool_calls, 3);
    assert_eq!(run.state, RunState::OverBudget);
    let blockers = store(&f).comments(&f.issue).unwrap();
    assert!(
        blockers
            .iter()
            .any(|c| c.kind == CommentType::Blocker && c.to_lane == "human"),
        "{blockers:?}"
    );
}

#[test]
fn post_tool_counts_every_tool_name_not_only_the_edit_tools() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let tools = [
        "Read",
        "Grep",
        "Glob",
        "PowerShell",
        "WebFetch",
        "Agent",
        "mcp__plugin_context7_context7__query-docs",
        "Edit",
        "Bash",
    ];
    for (i, tool) in tools.iter().enumerate() {
        let payload = serde_json::json!({
            "session_id": "sess-1", "transcript_path": "C:/t/sess-1.jsonl", "hook_event_name": "PostToolUse",
            "tool_name": tool, "tool_input": {}, "tool_response": {}, "tool_use_id": format!("t{i}"), "duration_ms": 1
        });
        let (code, out, _) = hook(&f.wt, "post-tool", &env, &payload);
        assert_eq!((code, out.as_str()), (0, ""), "{tool}");
        let run = store(&f).get_run(&f.run_id).unwrap().unwrap();
        assert_eq!(run.tool_calls, i as i64 + 1, "after {tool}");
    }
}

#[test]
fn stop_blocks_once_until_finish_then_allows() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let stop = |active: bool, msg: &str| {
        serde_json::json!({
            "session_id": "sess-1", "transcript_path": "C:/x.jsonl", "hook_event_name": "Stop",
            "stop_hook_active": active, "last_assistant_message": msg, "background_tasks": [], "session_crons": []
        })
    };
    let (code, out, _) = hook(&f.wt, "stop", &env, &stop(false, "I think I am done"));
    assert_eq!(code, 0);
    let v: serde_json::Value = serde_json::from_str(&out).expect("block json");
    assert_eq!(v["decision"], "block");
    assert!(
        v["reason"].as_str().unwrap().contains("issue finish asf-1"),
        "{v}"
    );
    // second stop while the hook is already active: let Claude stop (no loop)
    let (code, out, _) = hook(&f.wt, "stop", &env, &stop(true, "really done"));
    assert_eq!((code, out.as_str()), (0, ""));
    let ev = store(&f).events_since(0, 100).unwrap();
    assert!(ev
        .iter()
        .any(|e| e.kind == "run.stop" && e.payload["last_assistant_message"] == "I think I am done"));

    // after the finish ritual the stop hook is silent
    let report = f.wt.join("report.md");
    std::fs::write(&report, "# done\n").unwrap();
    f.repo.ok(&[
        "--lane",
        "asf-1",
        "issue",
        "finish",
        "asf-1",
        "--report",
        report.to_str().unwrap(),
    ]);
    let (code, out, _) = hook(&f.wt, "stop", &env, &stop(false, "done"));
    assert_eq!((code, out.as_str()), (0, ""));
    let run = store(&f).get_run(&f.run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::Finishing);
    assert!(run.report_path.as_deref().unwrap().ends_with("report.md"));
}

#[test]
fn status_updates_cost_and_trips_budget_once() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let status = |cost: f64| {
        serde_json::json!({
            "session_id": "sess-1", "transcript_path": "C:/x.jsonl",
            "cost": { "total_cost_usd": cost, "total_duration_ms": 1000 },
            "context_window": { "total_input_tokens": 1200, "total_output_tokens": 300 }
        })
    };
    let (code, out, _) = hook(&f.wt, "status", &env, &status(0.5));
    assert_eq!(code, 0);
    assert!(out.contains("asf-1") && out.contains("$0.50"), "{out}");
    let run = store(&f).get_run(&f.run_id).unwrap().unwrap();
    assert_eq!(run.cost_usd, 0.5);
    assert_eq!(run.input_tokens, 1200);
    assert_eq!(run.state, RunState::Working);

    let (code, out, _) = hook(&f.wt, "status", &env, &status(1.5));
    assert_eq!(code, 0);
    assert!(out.contains("OVER BUDGET"), "{out}");
    let run = store(&f).get_run(&f.run_id).unwrap().unwrap();
    assert_eq!(run.state, RunState::OverBudget);
    let n = store(&f)
        .comments(&f.issue)
        .unwrap()
        .iter()
        .filter(|c| c.kind == CommentType::Blocker)
        .count();
    assert_eq!(n, 1);
    hook(&f.wt, "status", &env, &status(1.6));
    let n = store(&f)
        .comments(&f.issue)
        .unwrap()
        .iter()
        .filter(|c| c.kind == CommentType::Blocker)
        .count();
    assert_eq!(n, 1, "BLOCKER posted once");
    // once over budget, pre-tool denies everything
    let (_, out, _) = hook(
        &f.wt,
        "pre-tool",
        &env,
        &pre_tool(&f.wt.join("src").join("ok.rs"), "Edit"),
    );
    assert!(out.contains("deny") && out.contains("budget"), "{out}");
}

#[test]
fn pre_tool_always_allows_the_run_report_path() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    // the brief tells the worker to write .factory/runs/<id>/report.md relative to the worktree
    let report = f.wt.join(".factory").join("runs").join("asf-1").join("report.md");
    let (code, out, _) = hook(&f.wt, "pre-tool", &env, &pre_tool(&report, "Write"));
    assert_eq!(
        (code, out.as_str()),
        (0, ""),
        "report path must not be scope-checked"
    );
    // but not arbitrary files under .factory
    let other = f.wt.join(".factory").join("config.toml");
    let (_, out, _) = hook(&f.wt, "pre-tool", &env, &pre_tool(&other, "Write"));
    assert!(out.contains("deny"), "{out}");
}

#[test]
fn pre_tool_denies_dot_dot_traversal_even_under_the_report_dir() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let sneaky =
        f.wt.join(".factory")
            .join("runs")
            .join("asf-1")
            .join("..")
            .join("..")
            .join("..")
            .join("Cargo.toml");
    let (code, out, _) = hook(&f.wt, "pre-tool", &env, &pre_tool(&sneaky, "Write"));
    assert_eq!(code, 0);
    assert!(out.contains("deny"), "{out}");
    let dotted = f.wt.join("src").join(".").join("..").join("Cargo.toml");
    let (_, out, _) = hook(&f.wt, "pre-tool", &env, &pre_tool(&dotted, "Edit"));
    assert!(out.contains("deny"), "{out}");
}

// ---- the usage reading (asf-253); every number below is invented ----

#[test]
fn status_records_both_usage_windows_in_the_file_every_repository_shares() {
    let f = fixture(None);
    let user = tempfile::tempdir().unwrap();
    // the directory does not exist yet
    let private = user.path().join("klobuk").join("private.toml");
    let private = private.to_string_lossy().into_owned();
    let file = user.path().join("klobuk").join("limits.json");
    let env = [
        ("KLOBUK_RUN", f.run_id.as_str()),
        (common::ENV_PRIVATE_FILE, private.as_str()),
    ];
    let read =
        || -> serde_json::Value { serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap() };
    let now = || time::OffsetDateTime::now_utc().unix_timestamp();

    // before the first response of a session there is nothing to record
    let (code, out, _) = hook(&f.wt, "status", &env, &serde_json::json!({ "session_id": "s" }));
    assert!(code == 0 && out.contains("asf-1"), "{out}");
    assert!(!file.exists());

    let before = now();
    let both = serde_json::json!({ "rate_limits": {
        "five_hour": { "used_percentage": 23.5, "resets_at": 1_900_000_000 },
        "seven_day": { "used_percentage": 41.2, "resets_at": 1_900_400_000 } } });
    let (code, out, _) = hook(&f.wt, "status", &env, &both);
    assert!(
        code == 0 && out.contains("asf-1"),
        "the status line still prints: {out}"
    );
    let v = read();
    assert_eq!(v["five_hour"]["used_percentage"], 23.5);
    assert_eq!(v["five_hour"]["resets_at"], 1_900_000_000_i64);
    assert_eq!(v["seven_day"]["used_percentage"], 41.2);
    assert_eq!(v["seven_day"]["resets_at"], 1_900_400_000_i64);
    let seen = v["five_hour"]["observed_at"].as_i64().unwrap();
    assert!((before..=now()).contains(&seen), "{v}");

    // a window that is absent stays as it was
    let one = serde_json::json!({ "rate_limits": {
        "five_hour": { "used_percentage": 30, "resets_at": 1_900_000_000 } } });
    hook(&f.wt, "status", &env, &one);
    let v = read();
    assert_eq!(v["five_hour"]["used_percentage"], 30.0);
    assert_eq!(v["seven_day"]["used_percentage"], 41.2);

    // a broken file is replaced, never fatal
    std::fs::write(&file, "{ not json").unwrap();
    let (code, out, _) = hook(&f.wt, "status", &env, &one);
    assert!(code == 0 && out.contains("asf-1"), "{out}");
    let v = read();
    assert_eq!(v["five_hour"]["used_percentage"], 30.0);
    assert!(v["seven_day"].is_null(), "{v}");

    // the limits are the account's: a session with no run context records them too
    let other = [(common::ENV_PRIVATE_FILE, private.as_str())];
    let low = serde_json::json!({ "rate_limits": {
        "five_hour": { "used_percentage": 31, "resets_at": 1_900_000_000 } } });
    assert_eq!(hook(&f.wt, "status", &other, &low).0, 0);
    assert_eq!(read()["five_hour"]["used_percentage"], 31.0);

    let left: Vec<_> = std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["limits.json"], "no temporary file stays behind");
}

#[test]
fn an_idle_sessions_timer_runs_keep_the_time_of_its_last_response() {
    let f = fixture(None);
    let user = tempfile::tempdir().unwrap();
    let private = user.path().join("private.toml").to_string_lossy().into_owned();
    let file = user.path().join("limits.json");
    let env = [(common::ENV_PRIVATE_FILE, private.as_str())];
    let run = |session: &str, api_ms: u64, used: u32| {
        let input = serde_json::json!({
            "session_id": session,
            "cost": { "total_api_duration_ms": api_ms },
            "rate_limits": { "five_hour": { "used_percentage": used, "resets_at": 1_900_000_000 } }
        });
        assert_eq!(hook(&f.wt, "status", &env, &input).0, 0);
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        (
            v["five_hour"]["used_percentage"].as_f64().unwrap(),
            v["five_hour"]["observed_at"].as_i64().unwrap(),
        )
    };
    run("idle", 2_000, 52);
    // that response is ten minutes old by now
    let long_ago = time::OffsetDateTime::now_utc().unix_timestamp() - 600;
    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    v["five_hour"]["observed_at"] = long_ago.into();
    v["sessions"]["idle"]["answered_at"] = long_ago.into();
    std::fs::write(&file, v.to_string()).unwrap();

    // the timer of `refreshInterval`: nothing new, nothing younger
    assert_eq!(run("idle", 2_000, 52), (52.0, long_ago));
    // another session's fresh response, then the idle one again with its old, lower numbers
    let (used, seen) = run("busy", 700, 69);
    assert!(used == 69.0 && seen > long_ago);
    assert_eq!(run("idle", 2_000, 52), (69.0, seen));
}

#[test]
fn a_status_line_refresh_that_spent_nothing_is_no_sign_of_life() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let status = |cost: f64| {
        serde_json::json!({
            "cost": { "total_cost_usd": cost },
            "context_window": { "total_input_tokens": 1200, "total_output_tokens": 300 }
        })
    };
    let seen = |at: Option<&str>| {
        if let Some(at) = at {
            let patch = RunPatch {
                last_seen_at: Some(at.into()),
                ..RunPatch::default()
            };
            store(&f).update_run(&f.run_id, &patch).unwrap();
        }
        store(&f).get_run(&f.run_id).unwrap().unwrap().last_seen_at
    };
    hook(&f.wt, "status", &env, &status(0.5));
    let long_ago = "2020-01-01T00:00:00Z";
    seen(Some(long_ago));
    // the timer of `refreshInterval`: the same numbers again
    hook(&f.wt, "status", &env, &status(0.5));
    assert_eq!(seen(None).as_deref(), Some(long_ago));
    hook(&f.wt, "status", &env, &status(0.6));
    assert_ne!(seen(None).as_deref(), Some(long_ago));
}

// ---- one BLOCKER per budget crossing (asf-287); every number below is invented ----

fn status_of_cost(f: &Fixture, cost: f64) -> String {
    let payload = serde_json::json!({
        "session_id": "sess-1", "transcript_path": "C:/x.jsonl",
        "cost": { "total_cost_usd": cost, "total_duration_ms": 1000 },
        "context_window": { "total_input_tokens": 1200, "total_output_tokens": 300 }
    });
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let (code, out, _) = hook(&f.wt, "status", &env, &payload);
    assert_eq!(code, 0);
    out
}

fn blockers(f: &Fixture) -> usize {
    store(f)
        .comments(&f.issue)
        .unwrap()
        .iter()
        .filter(|c| c.kind == CommentType::Blocker)
        .count()
}

fn run_of(f: &Fixture) -> Run {
    store(f).get_run(&f.run_id).unwrap().unwrap()
}

fn set_state(f: &Fixture, state: RunState) {
    let patch = RunPatch {
        state: Some(state),
        ..RunPatch::default()
    };
    store(f).update_run(&f.run_id, &patch).unwrap();
}

#[test]
fn a_run_moved_back_to_working_while_over_budget_is_stopped_again_without_a_second_blocker() {
    let f = fixture(None);
    status_of_cost(&f, 1.5);
    assert_eq!((run_of(&f).state, blockers(&f)), (RunState::OverBudget, 1));

    // something else moved the state (a send-back reopens a run): the crossing is the same one
    set_state(&f, RunState::Working);
    assert!(status_of_cost(&f, 1.6).contains("OVER BUDGET"));
    assert_eq!((run_of(&f).state, blockers(&f)), (RunState::OverBudget, 1));
}

#[test]
fn crossing_a_raised_budget_files_a_new_blocker() {
    let f = fixture(None);
    status_of_cost(&f, 1.5);
    status_of_cost(&f, 1.7);
    assert_eq!(blockers(&f), 1);

    f.repo.ok(&["run", "budget", f.issue.as_str(), "3"]);
    status_of_cost(&f, 2.5);
    assert_eq!((run_of(&f).state, blockers(&f)), (RunState::Working, 1));

    status_of_cost(&f, 3.5);
    assert_eq!((run_of(&f).state, blockers(&f)), (RunState::OverBudget, 2));
    status_of_cost(&f, 3.6);
    assert_eq!(blockers(&f), 2);
}

#[test]
fn a_cap_stopped_run_that_then_crosses_its_budget_files_the_budget_blocker() {
    let f = fixture(None);
    set_state(&f, RunState::OverBudget);
    status_of_cost(&f, 1.5);
    status_of_cost(&f, 1.6);
    assert_eq!((run_of(&f).state, blockers(&f)), (RunState::OverBudget, 1));
}

#[test]
fn a_status_line_over_budget_does_not_take_back_a_run_that_has_moved_on() {
    let f = fixture(None);
    status_of_cost(&f, 1.5);
    for state in [
        RunState::Finishing,
        RunState::Verifying,
        RunState::Succeeded,
        RunState::Aborted,
    ] {
        set_state(&f, state);
        status_of_cost(&f, 1.6);
        assert_eq!((run_of(&f).state, blockers(&f)), (state, 1));
    }
}

#[test]
fn a_run_waiting_on_a_dialog_is_stopped_when_it_crosses_its_budget() {
    let f = fixture(None);
    set_state(&f, RunState::Blocked);
    status_of_cost(&f, 1.5);
    assert_eq!((run_of(&f).state, blockers(&f)), (RunState::OverBudget, 1));
}

// ---- AskUserQuestion: the dialog is the record ------------------------------------------------

fn question(text: &str, options: &[(&str, &str)]) -> serde_json::Value {
    let options: Vec<_> = options
        .iter()
        .map(|(label, description)| serde_json::json!({ "label": label, "description": description }))
        .collect();
    serde_json::json!({ "question": text, "header": "Pick", "options": options, "multiSelect": false })
}

/// The hook input of a dialog; `response` is the `tool_response` of the PostToolUse one.
fn dialog(questions: &[serde_json::Value], response: Option<serde_json::Value>) -> serde_json::Value {
    let mut v = serde_json::json!({
        "session_id": "s1",
        "tool_name": "AskUserQuestion",
        "tool_use_id": "toolu_1",
        "tool_input": { "questions": questions },
    });
    if let Some(mut r) = response {
        r["questions"] = serde_json::json!(questions);
        v["tool_response"] = r;
    }
    v
}

fn run_dialog(f: &Fixture, questions: &[serde_json::Value], response: Option<serde_json::Value>) {
    common::set_questions(f.repo.path(), "dialog");
    let env = [
        ("KLOBUK_RUN", f.run_id.as_str()),
        ("KLOBUK_ISSUE", f.issue.as_str()),
    ];
    let (code, out, err) = hook(&f.wt, "pre-tool", &env, &dialog(questions, None));
    assert_eq!((code, out.as_str()), (0, ""), "{err}");
    if response.is_some() {
        let (code, _, err) = hook(&f.wt, "post-tool", &env, &dialog(questions, response));
        assert_eq!(code, 0, "{err}");
    }
}

fn of_kind(f: &Fixture, kind: CommentType) -> Vec<Comment> {
    let list = store(f).comments(&f.issue).unwrap();
    list.into_iter().filter(|c| c.kind == kind).collect()
}

fn drink() -> serde_json::Value {
    question("Which drink?", &[("Tea", "hot leaves"), ("Coffee", "hot beans")])
}

#[test]
fn a_one_question_dialog_is_recorded_with_its_options_and_its_choice() {
    let f = fixture(None);
    let answers = serde_json::json!({ "answers": { "Which drink?": "Tea" } });
    run_dialog(&f, &[drink()], Some(answers));
    let asked = of_kind(&f, CommentType::Question);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].author, format!("agent:{}", f.issue));
    assert_eq!(asked[0].to_lane, "human");
    assert!(asked[0].body.starts_with("Which drink?\n"), "{}", asked[0].body);
    for part in ["Tea", "hot leaves", "Coffee", "hot beans"] {
        assert!(asked[0].body.contains(part), "{part}: {}", asked[0].body);
    }
    let answered = of_kind(&f, CommentType::Answer);
    assert_eq!(answered.len(), 1);
    assert_eq!(
        (answered[0].reply_to, answered[0].body.as_str()),
        (Some(asked[0].id), "Tea")
    );
}

#[test]
fn a_two_question_dialog_gets_one_answer_per_question() {
    let f = fixture(None);
    let size = question("Which size?", &[("Small", "one cup"), ("Large", "two cups")]);
    let answers = serde_json::json!({ "answers": { "Which drink?": "Coffee", "Which size?": "Large" } });
    run_dialog(&f, &[drink(), size], Some(answers));
    let asked = of_kind(&f, CommentType::Question);
    let answered = of_kind(&f, CommentType::Answer);
    assert_eq!((asked.len(), answered.len()), (2, 2));
    let got: Vec<_> = answered.iter().map(|a| (a.reply_to, a.body.as_str())).collect();
    assert_eq!(got, [(Some(asked[0].id), "Coffee"), (Some(asked[1].id), "Large")]);
}

#[test]
fn a_typed_answer_is_recorded_as_typed() {
    let f = fixture(None);
    run_dialog(
        &f,
        &[drink()],
        Some(serde_json::json!({ "answers": {}, "response": "water, please" })),
    );
    let answered = of_kind(&f, CommentType::Answer);
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0].body, "water, please");
}

#[test]
fn a_dialog_closed_without_a_choice_leaves_the_question_open() {
    let f = fixture(None);
    run_dialog(&f, &[drink()], None);
    assert_eq!(of_kind(&f, CommentType::Question).len(), 1);
    assert!(of_kind(&f, CommentType::Answer).is_empty());
}

fn scope_question() -> serde_json::Value {
    question(
        "SCOPE: docs/a.md because the page is there",
        &[("Grant docs/a.md", "add it"), ("Refuse", "keep the scope")],
    )
}

fn scope_of(f: &Fixture) -> Vec<String> {
    store(f).get_issue(&f.issue).unwrap().unwrap().file_scope
}

#[test]
fn a_granted_scope_request_is_in_the_scope_when_the_dialog_returns() {
    let f = fixture(None);
    let q = "SCOPE: docs/a.md because the page is there";
    run_dialog(
        &f,
        &[scope_question()],
        Some(serde_json::json!({ "answers": { q: "Grant docs/a.md" } })),
    );
    assert_eq!(scope_of(&f), ["src/**", "docs/a.md"]);
    let answered = of_kind(&f, CommentType::Answer);
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0].author, "human");
    assert!(
        answered[0].body.starts_with("scope extended:"),
        "{}",
        answered[0].body
    );
}

#[test]
fn a_refused_scope_request_changes_nothing_but_is_answered() {
    let f = fixture(None);
    let q = "SCOPE: docs/a.md because the page is there";
    run_dialog(
        &f,
        &[scope_question()],
        Some(serde_json::json!({ "answers": { q: "Refuse" } })),
    );
    assert_eq!(scope_of(&f), ["src/**"]);
    let answered = of_kind(&f, CommentType::Answer);
    assert_eq!(answered.len(), 1);
    assert_eq!(answered[0].body, "Refuse");
}

#[test]
fn a_worker_may_stop_on_an_open_blocker_and_every_hook_says_the_session_is_alive() {
    let f = fixture(None);
    let env = [
        ("KLOBUK_RUN", f.run_id.as_str()),
        ("KLOBUK_ISSUE", f.issue.as_str()),
    ];
    f.repo.ok(&[
        "--lane",
        f.issue.as_str(),
        "issue",
        "comment",
        f.issue.as_str(),
        "--type",
        "BLOCKER",
        "--to",
        "human",
        "--body",
        "ffmpeg is missing",
    ]);
    let (code, out, _) = hook(
        &f.wt,
        "stop",
        &env,
        &serde_json::json!({ "stop_hook_active": false }),
    );
    assert_eq!((code, out.as_str()), (0, ""), "no finish ritual is demanded");
    let alive = f
        .repo
        .path()
        .join(".factory/runs")
        .join(f.issue.as_str())
        .join("alive");
    assert!(std::fs::read_to_string(alive).unwrap().starts_with(&f.run_id));
}

fn two_scope_dialog(second_choice: &str) -> Fixture {
    let f = fixture(None);
    let other = "SCOPE: docs/b.md because the index is there";
    let second = question(
        other,
        &[("Grant docs/b.md", "add it"), ("Refuse", "keep the scope")],
    );
    let mut answers = serde_json::json!({});
    answers["SCOPE: docs/a.md because the page is there"] = serde_json::json!("Grant docs/a.md");
    answers[other] = serde_json::json!(second_choice);
    let response = serde_json::json!({ "answers": answers });
    run_dialog(&f, &[scope_question(), second], Some(response));
    f
}

fn answer_bodies(f: &Fixture) -> Vec<String> {
    of_kind(f, CommentType::Answer)
        .into_iter()
        .map(|c| c.body)
        .collect()
}

#[test]
fn two_granted_scope_questions_of_one_dialog_add_both_paths() {
    let f = two_scope_dialog("Grant docs/b.md");
    assert_eq!(scope_of(&f), ["src/**", "docs/a.md", "docs/b.md"]);
    assert_eq!(
        answer_bodies(&f),
        ["scope extended: docs/a.md", "scope extended: docs/b.md"]
    );
}

#[test]
fn a_refusal_next_to_a_grant_is_recorded_as_a_refusal() {
    let f = two_scope_dialog("Refuse");
    assert_eq!(scope_of(&f), ["src/**", "docs/a.md"]);
    assert_eq!(answer_bodies(&f), ["scope extended: docs/a.md", "Refuse"]);
}

#[test]
fn a_grant_in_the_dialog_extends_the_scope_even_after_a_typed_answer_to_the_record() {
    let f = fixture(None);
    run_dialog(&f, &[scope_question()], None);
    let asked = of_kind(&f, CommentType::Question)[0].id.to_string();
    f.repo.ok(&[
        "issue",
        "comment",
        f.issue.as_str(),
        "--type",
        "ANSWER",
        "--to",
        f.issue.as_str(),
        "--reply-to",
        &asked,
        "--body",
        "see the dialog",
    ]);
    let q = "SCOPE: docs/a.md because the page is there";
    let env = [
        ("KLOBUK_RUN", f.run_id.as_str()),
        ("KLOBUK_ISSUE", f.issue.as_str()),
    ];
    let answers = serde_json::json!({ "answers": { q: "Grant docs/a.md" } });
    hook(
        &f.wt,
        "post-tool",
        &env,
        &dialog(&[scope_question()], Some(answers)),
    );
    assert_eq!(scope_of(&f), ["src/**", "docs/a.md"]);
    assert_eq!(of_kind(&f, CommentType::Answer).len(), 1);
}

/// The ids the store records as closed without a choice, and the QUESTIONs the human has not read.
fn closed_and_unread(f: &Fixture) -> (Vec<i64>, Vec<i64>) {
    let closed = store(f)
        .events_since(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "dialog.closed")
        .flat_map(|e| e.payload["ids"].as_array().cloned().unwrap_or_default())
        .filter_map(|v| v.as_i64())
        .collect();
    let unread = store(f)
        .inbox("human", true, false)
        .unwrap()
        .into_iter()
        .filter(|c| c.kind == CommentType::Question)
        .map(|c| c.id)
        .collect();
    (closed, unread)
}

#[test]
fn a_dialog_that_returns_without_an_answer_is_closed_and_stays_unread() {
    let f = fixture(None);
    run_dialog(&f, &[drink()], Some(serde_json::json!({ "answers": {} })));
    let id = of_kind(&f, CommentType::Question)[0].id;
    assert!(of_kind(&f, CommentType::Answer).is_empty());
    assert_eq!(closed_and_unread(&f), (vec![id], vec![id]));
}

#[test]
fn the_unanswered_question_of_a_two_question_dialog_is_closed() {
    let f = fixture(None);
    let size = question("Which size?", &[("Small", "one cup"), ("Large", "two cups")]);
    let answers = serde_json::json!({ "answers": { "Which drink?": "Coffee" } });
    run_dialog(&f, &[drink(), size], Some(answers));
    let asked = of_kind(&f, CommentType::Question);
    assert_eq!(of_kind(&f, CommentType::Answer).len(), 1);
    assert_eq!(closed_and_unread(&f), (vec![asked[1].id], vec![asked[1].id]));
}

#[test]
fn two_dialogs_pending_at_once_are_each_answered() {
    let f = fixture(None);
    common::set_questions(f.repo.path(), "dialog");
    let env = [
        ("KLOBUK_RUN", f.run_id.as_str()),
        ("KLOBUK_ISSUE", f.issue.as_str()),
    ];
    let of_call = |id: &str, q: serde_json::Value, answers: Option<serde_json::Value>| {
        let mut v = dialog(&[q], answers.map(|a| serde_json::json!({ "answers": a })));
        v["tool_use_id"] = id.into();
        v
    };
    hook(&f.wt, "pre-tool", &env, &of_call("a", scope_question(), None));
    hook(&f.wt, "pre-tool", &env, &of_call("b", drink(), None));
    let q = "SCOPE: docs/a.md because the page is there";
    let granted = serde_json::json!({ q: "Grant docs/a.md" });
    hook(
        &f.wt,
        "post-tool",
        &env,
        &of_call("a", scope_question(), Some(granted)),
    );
    assert_eq!(scope_of(&f), ["src/**", "docs/a.md"]);
    assert_eq!(of_kind(&f, CommentType::Answer).len(), 1);
    // the second dialog is still pending: its question stays unread for the human
    let unread = store(&f).inbox("human", true, false).unwrap();
    assert!(
        unread.iter().any(|c| c.body.starts_with("Which drink?")),
        "{unread:?}"
    );
    let tea = serde_json::json!({ "Which drink?": "Tea" });
    hook(&f.wt, "post-tool", &env, &of_call("b", drink(), Some(tea)));
    let answered: Vec<_> = of_kind(&f, CommentType::Answer)
        .into_iter()
        .map(|c| c.body)
        .collect();
    assert_eq!(answered, ["scope extended: docs/a.md", "Tea"]);
}

// ---- the hook messages, word for word (asf-307) ---------------------------------------------------

/// Compares without printing either side: a message can name a path of this machine.
#[track_caller]
fn assert_text(got: &str, want: &str) {
    let at = got.chars().zip(want.chars()).take_while(|(a, b)| a == b).count();
    let tail: String = want.chars().skip(at).take(40).collect();
    assert!(
        got == want,
        "the message differs at char {at}, expected there: {tail}"
    );
}

fn env_of(f: &Fixture) -> [(&str, &str); 1] {
    [("KLOBUK_RUN", f.run_id.as_str())]
}

/// The reason of the refused `Write` of `file`.
fn refusal(f: &Fixture, file: &Path) -> String {
    let (_, out, _) = hook(&f.wt, "pre-tool", &env_of(f), &pre_tool(file, "Write"));
    let v: serde_json::Value = serde_json::from_str(&out).expect("json decision");
    v["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap()
        .to_string()
}

fn block_reason(f: &Fixture, event: &str, input: &serde_json::Value) -> String {
    let (_, out, _) = hook(&f.wt, event, &env_of(f), input);
    let v: serde_json::Value = serde_json::from_str(&out).expect("block json");
    assert_eq!(v["decision"], "block");
    v["reason"].as_str().unwrap().to_string()
}

/// `file` as a message shows it: a path under a home directory starts with `~`.
fn shown(file: &Path) -> String {
    redact_home_paths(&file.to_string_lossy(), &[]).into_owned()
}

#[test]
fn a_file_outside_the_scope_is_refused_with_the_scope_text() {
    let f = fixture(None);
    assert_text(
        &refusal(&f, &f.wt.join("Cargo.toml")),
        "klobuk: `Cargo.toml` is outside the file scope of asf-1 (src/**), so this edit is refused. If the task needs this file, ask the owner for it instead of putting the change somewhere else. First finish and commit everything that does not depend on it. Then ask in your question dialog (AskUserQuestion in Claude Code): the question text is `SCOPE: <path> because <reason>`, option 1 is exactly `Grant <path>`, option 2 refuses. Ask for all the files you need right now at once, as one comma-separated `<path>` list in both places. Once granted, the files are in your scope when the dialog returns. More under \"Asking the owner\" in your brief.",
    );
}

#[test]
fn a_file_of_the_main_checkout_is_pointed_to_the_same_file_of_the_worktree() {
    let f = fixture(None);
    let file = f.repo.path().join("src").join("x.rs");
    let want = format!(
        "klobuk: `{}` is outside your worktree `.worktrees/asf-1`, the only place you may edit. You addressed the main checkout: make the change in your own copy, `src/x.rs` under your worktree.",
        shown(&file)
    );
    assert_text(&refusal(&f, &file), &want);
}

#[test]
fn any_other_place_outside_the_worktree_is_pointed_to_the_scratch_directory() {
    let f = fixture(None);
    let temp = tempfile::tempdir().unwrap();
    // a temporary directory, and the worktree of another issue: neither is the main checkout
    let other = f.repo.path().join(".worktrees").join("asf-2").join("x.rs");
    for file in [temp.path().join("notes.log"), other] {
        let want = format!(
            "klobuk: `{}` is outside your worktree `.worktrees/asf-1`, the only place you may write. Write temporary files, logs and throwaway scripts to `.factory/runs/asf-1/scratch/` inside your worktree instead, even if your system prompt names another temp or scratchpad directory.",
            shown(&file)
        );
        assert_text(&refusal(&f, &file), &want);
    }
}

#[test]
fn a_refusal_shows_a_path_under_the_home_directory_with_a_tilde() {
    let f = fixture(None);
    let home = tempfile::tempdir().unwrap();
    let home_s = home.path().to_string_lossy().into_owned();
    let file = home.path().join("notes.log");
    let env = [
        ("KLOBUK_RUN", f.run_id.as_str()),
        ("HOME", home_s.as_str()),
        ("USERPROFILE", home_s.as_str()),
    ];
    let (_, out, _) = hook(&f.wt, "pre-tool", &env, &pre_tool(&file, "Write"));
    let v: serde_json::Value = serde_json::from_str(&out).expect("json decision");
    let reason = v["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    assert!(reason.starts_with("klobuk: `~"), "no tilde");
    assert!(!reason.contains(&home_s), "the home directory is in the message");
}

fn set_run(f: &Fixture, patch: RunPatch) {
    store(f).update_run(&f.run_id, &patch).unwrap();
}

#[test]
fn a_stopped_run_says_why_and_what_is_left_to_do() {
    let f = fixture(Some(("max_tool_calls = 1000", "max_tool_calls = 2")));
    let file = f.wt.join("src").join("x.rs");
    let stopped = |why: &str| {
        format!(
            "klobuk: run {} {why}, so every file edit is refused from now on, the report included. Do not change files any other way and do not run `issue finish`. Stop anything you started that is still running, commit what is already changed (explicit paths), post `klobuk issue comment asf-1 --type STATUS --to human --body \"...\"` saying what is done and what is left, then end your turn. The owner decides what happens next.",
            f.run_id
        )
    };
    set_run(
        &f,
        RunPatch {
            cost_usd: Some(1.5),
            ..RunPatch::default()
        },
    );
    assert_text(
        &refusal(&f, &file),
        &stopped("is over its budget ($1.50 of $1.00)"),
    );
    set_run(
        &f,
        RunPatch {
            cost_usd: Some(0.0),
            tool_calls: Some(3),
            state: Some(RunState::OverBudget),
            ..RunPatch::default()
        },
    );
    assert_text(&refusal(&f, &file), &stopped("exceeded max_tool_calls (2)"));
    set_state(&f, RunState::Aborted);
    let want = format!(
        "klobuk: run {} is aborted. Stop anything you started that is still running and end your turn. Change and commit nothing.",
        f.run_id
    );
    assert_text(&refusal(&f, &file), &want);
}

fn tool_done() -> serde_json::Value {
    serde_json::json!({ "session_id": "s", "tool_name": "Bash", "tool_input": {}, "tool_response": {}, "tool_use_id": "t" })
}

#[test]
fn the_tool_call_cap_tells_a_worker_to_commit_and_report() {
    let f = fixture(Some(("max_tool_calls = 1000", "max_tool_calls = 1")));
    set_run(
        &f,
        RunPatch {
            tool_calls: Some(1),
            ..RunPatch::default()
        },
    );
    assert_text(
        &block_reason(&f, "post-tool", &tool_done()),
        "klobuk: tool-call cap (1) reached for asf-1. Stop working on the task: every further file edit is refused, the report included. Do not change files any other way and do not run `issue finish`. Stop anything you started that is still running, commit what is already changed (explicit paths), post `klobuk issue comment asf-1 --type STATUS --to human --body \"...\"` saying what is done and what is left, then end your turn. The owner decides what happens next.",
    );
}

#[test]
fn the_tool_call_cap_tells_a_reviewer_to_end_without_a_decision() {
    let mut f = fixture(Some(("max_tool_calls = 1000", "max_tool_calls = 1")));
    let review = store(&f)
        .create_issue(&NewIssue {
            title: "review".into(),
            kind: IssueType::Review,
            ..NewIssue::default()
        })
        .unwrap();
    let run = store(&f)
        .create_run(&NewRun {
            issue_id: review.id.clone(),
            runtime: "fake".into(),
            worktree: ".worktrees/asf-1".into(),
            branch: "feat/asf-1".into(),
            base_sha: "base".into(),
            budget_usd: Some(1.0),
        })
        .unwrap();
    f.run_id = run.id;
    set_run(
        &f,
        RunPatch {
            state: Some(RunState::Working),
            tool_calls: Some(1),
            ..RunPatch::default()
        },
    );
    let want = format!(
        "klobuk: tool-call cap (1) reached for {}. Stop reviewing and end your turn now without posting a DECISION, although your brief asks for one: an unfinished review must not merge anything. The owner has been told and decides what happens next.",
        review.id
    );
    assert_text(&block_reason(&f, "post-tool", &tool_done()), &want);
}

fn stop_input(tasks: Option<serde_json::Value>) -> serde_json::Value {
    let mut v = serde_json::json!({ "hook_event_name": "Stop", "stop_hook_active": false });
    if let Some(tasks) = tasks {
        v["background_tasks"] = tasks;
    }
    v
}

const NOT_FINISHED: &str = "klobuk: asf-1 is not finished yet. Once every command you started has ended, commit everything (`git status` clean), write the report to `.factory/runs/asf-1/report.md` under the headings \"Finish ritual\" in your brief gives, and run `klobuk issue finish asf-1 --report .factory/runs/asf-1/report.md`. If you cannot finish without a decision from the owner, ask in your question dialog (AskUserQuestion in Claude Code) as \"Asking the owner\" says. Only when there is nothing to ask, such as a broken tool or machine, post `klobuk issue comment asf-1 --type BLOCKER --to human --body \"...\"` and end your turn.";

fn still_running(tasks: &str) -> String {
    format!("klobuk: asf-1 is not finished and something you started is still running: {tasks}. Do not end your turn while it runs and do not start it a second time: wait for it in the foreground, as \"Running commands\" in your brief describes. If it can never end by itself (a server, a watcher), stop it. Then commit, write the report and run `klobuk issue finish asf-1 --report .factory/runs/asf-1/report.md`, as \"Finish ritual\" in your brief says.")
}

#[test]
fn a_stop_without_running_tasks_gets_the_finish_text() {
    let f = fixture(None);
    for tasks in [None, Some(serde_json::json!([]))] {
        assert_text(&block_reason(&f, "stop", &stop_input(tasks)), NOT_FINISHED);
    }
}

#[test]
fn a_stop_while_a_command_runs_tells_the_worker_to_wait_for_it() {
    let f = fixture(None);
    let tasks = serde_json::json!([
        { "id": "b1", "type": "shell", "status": "running", "description": "tests", "command": "cargo test\n  -p demo" }
    ]);
    assert_text(
        &block_reason(&f, "stop", &stop_input(Some(tasks))),
        &still_running("`cargo test -p demo`"),
    );
}

#[test]
fn a_stop_names_at_most_three_tasks_each_cut_short() {
    let f = fixture(None);
    let long = "ż".repeat(100);
    let tasks = serde_json::json!([
        { "type": "shell", "command": long },
        { "type": "subagent", "description": "read the docs" },
        { "type": "monitor" },
        { "type": "shell", "command": "the fourth" }
    ]);
    let cut = format!("{}…", "ż".repeat(79));
    assert_text(
        &block_reason(&f, "stop", &stop_input(Some(tasks))),
        &still_running(&format!("`{cut}`, `read the docs`, `monitor`")),
    );
}

#[test]
fn a_task_command_under_the_home_directory_is_shown_with_a_tilde() {
    let f = fixture(None);
    let tasks = serde_json::json!([{ "type": "shell", "command": "ls /home/sample-user/data" }]);
    assert_text(
        &block_reason(&f, "stop", &stop_input(Some(tasks))),
        &still_running("`ls ~/data`"),
    );
}

#[test]
fn a_stop_with_a_running_task_stays_silent_while_the_human_is_asked() {
    let f = fixture(None);
    run_dialog(&f, &[drink()], None);
    let tasks = serde_json::json!([{ "type": "shell", "command": "cargo test" }]);
    let (code, out, _) = hook(&f.wt, "stop", &env_of(&f), &stop_input(Some(tasks)));
    assert_eq!((code, out.as_str()), (0, ""));
}

// ---- a question asked again (asf-307) -------------------------------------------------------------

fn call(f: &Fixture, event: &str, id: &str, q: serde_json::Value, answers: Option<serde_json::Value>) {
    common::set_questions(f.repo.path(), "dialog");
    let mut v = dialog(&[q], answers.map(|a| serde_json::json!({ "answers": a })));
    v["tool_use_id"] = id.into();
    let env = [
        ("KLOBUK_RUN", f.run_id.as_str()),
        ("KLOBUK_ISSUE", f.issue.as_str()),
    ];
    assert_eq!(hook(&f.wt, event, &env, &v).0, 0);
}

fn open_questions(f: &Fixture) -> Vec<String> {
    let comments = store(f).comments(&f.issue).unwrap();
    comments
        .iter()
        .filter(|q| q.kind == CommentType::Question && q.resolved_at.is_none())
        .filter(|q| {
            !comments
                .iter()
                .any(|a| a.kind == CommentType::Answer && a.reply_to == Some(q.id))
        })
        .map(|q| q.body.lines().next().unwrap().to_string())
        .collect()
}

fn finish(f: &Fixture) -> (serde_json::Value, i32) {
    let report = f.wt.join("report.md");
    std::fs::write(&report, "# done\n").unwrap();
    let report = report.to_str().unwrap();
    f.repo
        .json(&["--lane", "asf-1", "issue", "finish", "asf-1", "--report", report])
}

#[test]
fn a_question_asked_again_after_a_dialog_that_never_returned_is_one_question() {
    let f = fixture(None);
    // the first dialog ends with an API error: no PostToolUse comes
    call(&f, "pre-tool", "a", drink(), None);
    call(&f, "pre-tool", "b", drink(), None);
    assert_eq!(open_questions(&f), ["Which drink?"]);
    call(
        &f,
        "post-tool",
        "b",
        drink(),
        Some(serde_json::json!({ "Which drink?": "Tea" })),
    );
    assert!(open_questions(&f).is_empty());
    assert_eq!(finish(&f).1, 0);
}

#[test]
fn a_different_question_leaves_the_earlier_one_open() {
    let f = fixture(None);
    let size = question("Which size?", &[("Small", "one cup"), ("Large", "two cups")]);
    call(&f, "pre-tool", "a", drink(), None);
    call(&f, "pre-tool", "b", size.clone(), None);
    call(
        &f,
        "post-tool",
        "b",
        size,
        Some(serde_json::json!({ "Which size?": "Large" })),
    );
    assert_eq!(open_questions(&f), ["Which drink?"]);
    assert_ne!(finish(&f).1, 0);
}

#[test]
fn an_answered_question_asked_again_gets_no_second_answer() {
    let f = fixture(None);
    let tea = serde_json::json!({ "Which drink?": "Tea" });
    call(&f, "pre-tool", "a", drink(), None);
    call(&f, "post-tool", "a", drink(), Some(tea));
    call(&f, "pre-tool", "b", drink(), None);
    assert_eq!(of_kind(&f, CommentType::Answer).len(), 1);
    assert_eq!(open_questions(&f), ["Which drink?"]);
}

#[test]
fn another_worktree_is_no_main_checkout_when_the_config_spells_the_directory_with_a_dot() {
    let f = fixture(Some((
        "worktrees_dir = \".worktrees\"",
        "worktrees_dir = \"./.worktrees\"",
    )));
    let other = f.repo.path().join(".worktrees").join("asf-2").join("x.rs");
    assert!(refusal(&f, &other).contains("the only place you may write"));
}

// ---- `[worker] questions = "klobuk"`: the hook waits for the answers in the store (asf-319) ----------

/// Every wait of these tests ends long before this; it only keeps a broken hook from hanging them.
const PATIENCE: Duration = Duration::from_secs(120);

/// Starts the `PreToolUse` hook of a dialog and leaves it running. `minute_ms` is how long a minute of
/// `question_wait_minutes` lasts.
fn spawn_ask(f: &Fixture, questions: &[serde_json::Value], minute_ms: &str) -> Child {
    let mut c = Command::new(env!("CARGO_BIN_EXE_klobuk"));
    c.args(["hook", "pre-tool"])
        .current_dir(&f.wt)
        .env_remove("KLOBUK_ISSUE")
        .env("KLOBUK_RUN", &f.run_id)
        .env(common::ENV_PRIVATE_FILE, f.wt.join("no-private-file.toml"))
        .env("KLOBUK_TEST_MINUTE_MS", minute_ms)
        .env("PATH", path_with_klobuk())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    let input = dialog(questions, None).to_string();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    child
}

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < PATIENCE, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The recorded questions, once the hook waits on them.
fn waiting_for(f: &Fixture, count: usize) -> Vec<Comment> {
    until("the hook to wait", || {
        of_kind(f, CommentType::Question).len() == count && run_of(f).state == RunState::Blocked
    });
    of_kind(f, CommentType::Question)
}

fn answer(f: &Fixture, question: i64, body: &str) {
    let q = question.to_string();
    f.repo.ok(&[
        "--lane",
        "human",
        "issue",
        "comment",
        "asf-1",
        "--type",
        "ANSWER",
        "--reply-to",
        &q,
        "--body",
        body,
    ]);
}

/// What the hook printed, once it has ended.
fn decision(mut child: Child) -> serde_json::Value {
    until("the hook to end", || child.try_wait().unwrap().is_some());
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(text.trim()).expect("a JSON decision")
}

/// The answers of an `allow` decision, checked for the documented form.
fn answers_of(v: &serde_json::Value, questions: &[serde_json::Value]) -> serde_json::Value {
    let out = &v["hookSpecificOutput"];
    assert_eq!(out["hookEventName"], "PreToolUse");
    assert_eq!(out["permissionDecision"], "allow");
    assert_eq!(out["updatedInput"]["questions"], serde_json::json!(questions));
    out["updatedInput"]["answers"].clone()
}

#[test]
fn a_question_waits_for_the_answer_in_the_store_and_returns_it() {
    let f = fixture(None);
    let child = spawn_ask(&f, &[drink()], "60000");
    let asked = waiting_for(&f, 1);
    assert!(asked[0].body.contains("hot leaves"), "{}", asked[0].body);
    answer(&f, asked[0].id, "Tea");
    let v = decision(child);
    assert_eq!(
        answers_of(&v, &[drink()]),
        serde_json::json!({ "Which drink?": "Tea" })
    );
    assert_eq!(run_of(&f).state, RunState::Working);
    assert_eq!(of_kind(&f, CommentType::Answer).len(), 1);
}

#[test]
fn several_questions_are_returned_together_with_a_multi_choice_and_a_typed_text() {
    let f = fixture(None);
    let mut size = question("Which size?", &[("Small", "one cup"), ("Large", "two cups")]);
    size["multiSelect"] = true.into();
    let asked_now = [drink(), size];
    let mut child = spawn_ask(&f, &asked_now, "60000");
    let asked = waiting_for(&f, 2);
    let typed = "zażółć \"quoted\" $HOME `x`\nsecond line";
    answer(&f, asked[0].id, typed);
    // one answer of two hands nothing over
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        child.try_wait().unwrap().is_none(),
        "the hook ended with one answer of two"
    );
    answer(&f, asked[1].id, "Small, Large");
    let v = decision(child);
    assert_eq!(
        answers_of(&v, &asked_now),
        serde_json::json!({ "Which drink?": typed, "Which size?": "Small, Large" })
    );
}

#[test]
fn a_granted_scope_request_is_in_the_scope_when_the_answer_returns() {
    let f = fixture(None);
    let child = spawn_ask(&f, &[scope_question()], "60000");
    let asked = waiting_for(&f, 1);
    answer(&f, asked[0].id, "Grant docs/a.md");
    let v = decision(child);
    let answers = answers_of(&v, &[scope_question()]);
    assert_eq!(
        answers["SCOPE: docs/a.md because the page is there"],
        "Grant docs/a.md"
    );
    assert_eq!(scope_of(&f), ["src/**", "docs/a.md"]);
}

#[test]
fn after_the_wait_the_worker_is_told_to_end_and_the_question_stays_open() {
    let f = fixture(None);
    // 60 minutes of 10 ms
    let v = decision(spawn_ask(&f, &[drink()], "10"));
    let out = &v["hookSpecificOutput"];
    assert_eq!(out["permissionDecision"], "deny");
    let reason = out["permissionDecisionReason"].as_str().unwrap();
    for part in [
        "60 min",
        "stay open",
        "Commit",
        "do not ask again",
        "end your turn",
    ] {
        assert!(reason.contains(part), "{part}: {reason}");
    }
    assert!(of_kind(&f, CommentType::Answer).is_empty());
    assert_eq!(run_of(&f).state, RunState::Blocked);
    // and the stop hook lets the turn end
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let stop = serde_json::json!({ "hook_event_name": "Stop", "stop_hook_active": false });
    let (_, out, _) = hook(&f.wt, "stop", &env, &stop);
    assert_eq!(out, "", "a worker that waits may stop");
}

#[test]
fn a_question_asked_again_after_a_lost_session_takes_over_the_open_record() {
    let f = fixture(None);
    let mut lost = spawn_ask(&f, &[drink()], "60000");
    let first = waiting_for(&f, 1);
    lost.kill().unwrap();
    lost.wait().unwrap();
    let again = spawn_ask(&f, &[drink()], "60000");
    until("the second hook to record its call", || {
        let events = store(&f).events_since(0, 200).unwrap();
        events.iter().filter(|e| e.kind == "dialog.asked").count() == 2
    });
    assert_eq!(
        of_kind(&f, CommentType::Question).len(),
        1,
        "no second open record"
    );
    answer(&f, first[0].id, "Tea");
    assert_eq!(answers_of(&decision(again), &[drink()])["Which drink?"], "Tea");
}

#[test]
fn an_answer_given_while_the_session_was_lost_is_returned_at_once() {
    let f = fixture(None);
    let mut lost = spawn_ask(&f, &[drink()], "60000");
    let first = waiting_for(&f, 1);
    lost.kill().unwrap();
    lost.wait().unwrap();
    answer(&f, first[0].id, "Coffee");
    let v = decision(spawn_ask(&f, &[drink()], "60000"));
    assert_eq!(answers_of(&v, &[drink()])["Which drink?"], "Coffee");
    assert_eq!(of_kind(&f, CommentType::Question).len(), 1);
    // once delivered, the same question is a new one
    let next = spawn_ask(&f, &[drink()], "60000");
    let asked = waiting_for(&f, 2);
    answer(&f, asked[1].id, "Tea");
    assert_eq!(answers_of(&decision(next), &[drink()])["Which drink?"], "Tea");
}

#[test]
fn a_switch_to_dialog_holds_for_a_session_that_already_runs() {
    let f = fixture(None);
    let child = spawn_ask(&f, &[drink()], "60000");
    let asked = waiting_for(&f, 1);
    answer(&f, asked[0].id, "Tea");
    decision(child);
    common::set_questions(f.repo.path(), "dialog");
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let (code, out, _) = hook(&f.wt, "pre-tool", &env, &dialog(&[drink()], None));
    assert_eq!(
        (code, out.as_str()),
        (0, ""),
        "no decision: Claude Code draws its window"
    );
}

#[test]
fn a_run_that_is_over_is_not_promised_a_later_answer() {
    let f = fixture(None);
    let patch = RunPatch {
        state: Some(RunState::Succeeded),
        ..RunPatch::default()
    };
    store(&f).update_run(&f.run_id, &patch).unwrap();
    let v = decision(spawn_ask(&f, &[drink()], "10"));
    let out = &v["hookSpecificOutput"];
    assert_eq!(out["permissionDecision"], "deny");
    let reason = out["permissionDecisionReason"].as_str().unwrap();
    assert!(reason.contains("will not type"), "{reason}");
    assert!(!reason.contains("sends you the answers"), "{reason}");
    for part in ["stay open", "do not ask again", "end your turn"] {
        assert!(reason.contains(part), "{part}: {reason}");
    }
}

// ---- `PermissionRequest`: the hook waits for the owner's answer in the store (asf-239) ----------

/// The documented input of the event, with an invented call.
fn permission_input(tool: &str, tool_input: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "session_id": "sess-1",
        "transcript_path": "C:/x/sess-1.jsonl",
        "cwd": "D:/x",
        "permission_mode": "auto",
        "hook_event_name": "PermissionRequest",
        "tool_name": tool,
        "tool_input": tool_input,
        "permission_suggestions": []
    })
}

fn bash(command: &str, description: &str) -> serde_json::Value {
    permission_input(
        "Bash",
        serde_json::json!({ "command": command, "description": description }),
    )
}

/// Starts the hook and leaves it running; `minute_ms` is how long a minute of
/// `permission_wait_minutes` lasts.
fn spawn_permission(f: &Fixture, input: &serde_json::Value, minute_ms: &str) -> Child {
    let mut c = Command::new(env!("CARGO_BIN_EXE_klobuk"));
    c.args(["hook", "permission"])
        .current_dir(&f.wt)
        .env_remove("KLOBUK_ISSUE")
        .env("KLOBUK_RUN", &f.run_id)
        .env(common::ENV_PRIVATE_FILE, f.wt.join("no-private-file.toml"))
        .env("KLOBUK_TEST_MINUTE_MS", minute_ms)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = c.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    child
}

fn pending(f: &Fixture, count: usize) -> Vec<Permission> {
    until("the request to wait", || {
        store(f).pending_permissions().unwrap().len() == count
    });
    store(f).pending_permissions().unwrap()
}

/// What the ended hook printed; an empty text is "no decision".
fn printed(mut child: Child) -> String {
    until("the hook to end", || child.try_wait().unwrap().is_some());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Nothing but `behavior` (and a denial's `message`): no `updatedInput`, and no `updatedPermissions`
/// that would add a rule to the session.
fn assert_decision(child: Child, decision: serde_json::Value) {
    let v: serde_json::Value = serde_json::from_str(&printed(child)).expect("a JSON decision");
    assert_eq!(
        v,
        serde_json::json!({
            "hookSpecificOutput": { "hookEventName": "PermissionRequest", "decision": decision }
        })
    );
}

fn allow() -> serde_json::Value {
    serde_json::json!({ "behavior": "allow" })
}

fn permit(f: &Fixture, id: i64, answer: &[&str]) {
    let id = id.to_string();
    let mut args = vec!["--lane", "human", "run", "permit", id.as_str()];
    args.extend(answer);
    f.repo.ok(&args);
}

#[test]
fn a_permission_request_is_recorded_and_allowed_once() {
    let f = fixture(None);
    let input = bash("make orchard", "Build the orchard");
    let child = spawn_permission(&f, &input, "60000");
    let asked = pending(&f, 1);
    assert_eq!(asked[0].run_id, f.run_id);
    assert_eq!(asked[0].tool, "Bash");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&asked[0].input).unwrap(),
        input["tool_input"]
    );
    assert!(!asked[0].asked_at.is_empty());
    permit(&f, asked[0].id, &["once"]);
    assert_decision(child, allow());

    let again = spawn_permission(&f, &input, "60000");
    let asked_again = pending(&f, 1);
    assert_ne!(asked_again[0].id, asked[0].id, "once is once");
    permit(&f, asked_again[0].id, &["once"]);
    assert_decision(again, allow());
}

#[test]
fn a_denial_hands_the_owners_sentence_to_the_worker() {
    let f = fixture(None);
    let child = spawn_permission(&f, &bash("make orchard", "x"), "60000");
    let asked = pending(&f, 1);
    permit(&f, asked[0].id, &["deny", "prune with the script instead"]);
    assert_decision(
        child,
        serde_json::json!({
            "behavior": "deny",
            "message": "klobuk: the owner denied this call: prune with the script instead"
        }),
    );
}

#[test]
fn a_grant_for_the_run_answers_the_same_call_at_once_records_it_and_ends_with_the_run() {
    let f = fixture(None);
    let child = spawn_permission(&f, &bash("make orchard", "first words"), "60000");
    let first = pending(&f, 1)[0].clone();
    permit(&f, first.id, &["run"]);
    assert_decision(child, allow());

    // another description, same command: nobody is asked
    assert_decision(
        spawn_permission(&f, &bash("make orchard", "other words"), "60000"),
        allow(),
    );
    let covered = store(&f).permission(first.id + 1).unwrap().unwrap();
    assert_eq!(covered.covered_by, Some(first.id));
    assert_eq!(covered.state, PermissionState::Allowed);

    // another command asks
    let other = spawn_permission(&f, &bash("make orchard-all", "x"), "60000");
    let asked = pending(&f, 1);
    permit(&f, asked[0].id, &["once"]);
    assert_decision(other, allow());

    store(&f)
        .update_run(
            &f.run_id,
            &RunPatch {
                state: Some(RunState::Succeeded),
                ..RunPatch::default()
            },
        )
        .unwrap();
    let late = spawn_permission(&f, &bash("make orchard", "x"), "60000");
    assert_eq!(printed(late), "", "the grant ended with the run");
}

#[test]
fn with_no_answer_in_time_the_hook_says_nothing() {
    let f = fixture(Some((
        "permission_wait_minutes = 60",
        "permission_wait_minutes = 3",
    )));
    let child = spawn_permission(&f, &bash("make orchard", "x"), "200");
    assert_eq!(printed(child), "");
    let row = store(&f).permission(1).unwrap().unwrap();
    assert_eq!(row.state, PermissionState::Unanswered);
    let (code, ecode, _) = f.repo.err(&["run", "permit", "1", "once"]);
    assert_eq!((code, ecode.as_str()), (3, "conflict"));
}

#[test]
fn an_unreadable_store_gives_no_decision() {
    let f = fixture(None);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(f.repo.path().join(format!(".factory/factory.db{suffix}")));
    }
    std::fs::write(f.repo.path().join(".factory/factory.db"), "not a database").unwrap();
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let (code, out, _) = hook(&f.wt, "permission", &env, &bash("make orchard", "x"));
    assert_eq!((code, out.as_str()), (0, ""));
}

#[test]
fn the_windows_claude_code_asks_the_user_with_are_left_alone() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    for tool in ["AskUserQuestion", "ExitPlanMode"] {
        let input = permission_input(tool, serde_json::json!({ "questions": [] }));
        let (code, out, _) = hook(&f.wt, "permission", &env, &input);
        assert_eq!((code, out.as_str()), (0, ""), "{tool}");
    }
    assert!(store(&f).permission(1).unwrap().is_none());
}

#[test]
fn a_call_that_ran_after_the_sessions_own_prompt_closes_its_request() {
    let f = fixture(None);
    let input = bash("make orchard", "x");
    let child = spawn_permission(&f, &input, "60000");
    pending(&f, 1);
    let mut ran = input.clone();
    ran["hook_event_name"] = "PostToolUse".into();
    ran["tool_use_id"] = "toolu_9".into();
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    hook(&f.wt, "post-tool", &env, &ran);
    assert_eq!(printed(child), "");
    assert!(store(&f).pending_permissions().unwrap().is_empty());
}

#[test]
fn an_interrupt_closes_the_waiting_requests() {
    let f = fixture(None);
    let child = spawn_permission(&f, &bash("make orchard", "x"), "60000");
    pending(&f, 1);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    hook(
        &f.wt,
        "stop",
        &env,
        &serde_json::json!({ "hook_event_name": "Interrupt", "session_id": "sess-1" }),
    );
    assert_eq!(printed(child), "");
}

#[test]
fn only_the_owner_answers_a_request() {
    let f = fixture(None);
    let child = spawn_permission(
        &f,
        &bash("printf '\u{1b}[2J' && make orchard", "clear\u{7}"),
        "60000",
    );
    let id = pending(&f, 1)[0].id.to_string();

    // inside a worker run no `run` command works at all
    let out = Command::new(env!("CARGO_BIN_EXE_klobuk"))
        .args(["run", "permit", &id, "once"])
        .current_dir(f.repo.path())
        .env("KLOBUK_RUN", &f.run_id)
        .output()
        .unwrap();
    assert!(!out.status.success());
    // and a session that only lost the variable still stands in a worktree
    let out = Command::new(env!("CARGO_BIN_EXE_klobuk"))
        .args(["run", "permit", &id, "once"])
        .current_dir(&f.wt)
        .env_remove("KLOBUK_RUN")
        .env_remove("KLOBUK_ISSUE")
        .output()
        .unwrap();
    assert!(!out.status.success());
    // and naming the owner's lane from there changes nothing
    let out = Command::new(env!("CARGO_BIN_EXE_klobuk"))
        .args(["--lane", "human", "run", "permit", &id, "once"])
        .current_dir(&f.wt)
        .env_remove("KLOBUK_RUN")
        .env_remove("KLOBUK_ISSUE")
        .output()
        .unwrap();
    assert!(!out.status.success(), "a worktree is a worker's place");
    assert_eq!(store(&f).pending_permissions().unwrap().len(), 1);

    let (code, ecode, _) = f.repo.err(&["run", "permit", &id, "deny"]);
    assert_eq!((code, ecode.as_str()), (2, "usage"));
    let (code, ecode, _) = f.repo.err(&["run", "permit", &id, "once", "why"]);
    assert_eq!((code, ecode.as_str()), (2, "usage"));

    // the list shows the whole input, control characters written out
    let out = Command::new(env!("CARGO_BIN_EXE_klobuk"))
        .args(["run", "permit"])
        .current_dir(f.repo.path())
        .env_remove("KLOBUK_RUN")
        .env_remove("KLOBUK_ISSUE")
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("command: printf '‹U+001B›[2J' && make orchard"),
        "{text}"
    );
    assert!(text.contains("description: clear‹U+0007›"), "{text}");
    assert!(!text.contains('\u{1b}') && !text.contains('\u{7}'), "{text:?}");

    permit(&f, id.parse().unwrap(), &["once"]);
    assert_decision(child, allow());
}

/// `klobuk --lane human [--repo <repo>] run permit <id> once` started in `dir` by a session that
/// dropped its variables; whether it was accepted.
fn permit_from(f: &Fixture, dir: &Path, id: i64) -> bool {
    Command::new(env!("CARGO_BIN_EXE_klobuk"))
        .arg("--repo")
        .arg(f.repo.path())
        .args(["--lane", "human", "run", "permit", &id.to_string(), "once"])
        .current_dir(dir)
        .env_remove("KLOBUK_RUN")
        .env_remove("KLOBUK_ISSUE")
        .env(common::ENV_PRIVATE_FILE, f.wt.join("no-private-file.toml"))
        .output()
        .unwrap()
        .status
        .success()
}

fn waiting_request(f: &Fixture) -> i64 {
    store(f)
        .request_permission(&f.run_id, "Bash", r#"{"command":"make orchard"}"#)
        .unwrap()
        .id
}

#[test]
fn an_answer_is_taken_only_inside_the_repository_and_outside_its_worktrees() {
    let f = fixture(None);
    let id = waiting_request(&f);
    let outside = tempfile::tempdir().unwrap();
    assert!(!permit_from(&f, outside.path(), id), "outside the repository");
    let spare = f.repo.path().join(".worktrees/spare");
    std::fs::create_dir_all(&spare).unwrap();
    assert!(
        !permit_from(&f, &spare, id),
        "a worktree not named after an issue"
    );
    assert!(!permit_from(&f, &f.repo.path().join(".worktrees"), id));
    assert_eq!(store(&f).pending_permissions().unwrap().len(), 1);
    let sub = f.repo.path().join("src");
    std::fs::create_dir_all(&sub).unwrap();
    assert!(
        permit_from(&f, &sub, id),
        "a folder of the repository is the owner's"
    );
}

#[test]
fn a_worktrees_dir_written_another_way_is_still_the_workers_place() {
    for case in ["absolute", "with dots"] {
        let f = fixture(None);
        let id = waiting_request(&f);
        let written = match case {
            "absolute" => f
                .repo
                .path()
                .join(".worktrees")
                .to_string_lossy()
                .replace('\\', "/"),
            _ => ".factory/../.worktrees".to_string(),
        };
        let cfg = f.repo.path().join(".factory/config.toml");
        let text = std::fs::read_to_string(&cfg).unwrap();
        let old = "worktrees_dir = \".worktrees\"";
        assert!(text.contains(old), "the template names the worktrees directory");
        let new = format!("worktrees_dir = \"{written}\"");
        std::fs::write(&cfg, text.replace(old, &new)).unwrap();
        assert!(!permit_from(&f, &f.wt, id), "{case}");
        assert_eq!(store(&f).pending_permissions().unwrap().len(), 1, "{case}");
        assert!(
            permit_from(&f, f.repo.path(), id),
            "{case}: the root still answers"
        );
    }
}

/// What the loop reads to tell a worker that waits for its own work from one that left its task.
#[test]
fn stop_records_whether_the_session_waits_for_work_of_its_own() {
    let f = fixture(None);
    let env = [("KLOBUK_RUN", f.run_id.as_str())];
    let shell = serde_json::json!([{ "id": "b1", "type": "shell", "status": "running",
        "description": "tests", "command": "cargo test" }]);
    let wakeup = serde_json::json!([{ "id": "c1", "schedule": "30 9 * * *", "recurring": false,
        "prompt": "look at the tests again" }]);
    let none = serde_json::json!([]);
    for (tasks, crons, waits) in [
        (Some(&shell), Some(&none), true),
        (Some(&none), Some(&wakeup), true),
        (Some(&none), Some(&none), false),
        // a Claude Code that sends neither field says of nothing that it is still to come
        (None, None, false),
    ] {
        let mut input = serde_json::json!({
            "session_id": "sess-1", "transcript_path": "C:/x.jsonl", "hook_event_name": "Stop",
            "stop_hook_active": true, "last_assistant_message": "waiting"
        });
        if let (Some(tasks), Some(crons)) = (tasks, crons) {
            input["background_tasks"] = tasks.clone();
            input["session_crons"] = crons.clone();
        }
        let (code, out, _) = hook(&f.wt, "stop", &env, &input);
        assert_eq!((code, out.as_str()), (0, ""), "{input}");
        let last = store(&f).last_run_event(&f.run_id, "run.stop").unwrap().unwrap();
        assert_eq!(last.payload["waits_for_own_work"], waits, "{input}");
    }
}
