use klobuk_core::ports::LoopHost;
use klobuk_core::*;
use klobuk_runtime::FakeRuntime;

fn handle(name: &str) -> AgentHandle {
    AgentHandle {
        name: name.into(),
        pane_id: "f:p1".into(),
        workspace_id: "f:w1".into(),
    }
}

#[test]
fn default_script_happy_path_and_log() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    assert_eq!(rt.health().unwrap().name, "fake");
    let ws = rt
        .open_workspace(&OpenWorkspace {
            cwd: dir.path().to_path_buf(),
            label: "asf-1".into(),
            env: vec![],
        })
        .unwrap();
    assert_eq!(ws.workspace_id, "f:w1");
    assert_eq!(ws.pane_id, "f:p1");
    let info = rt
        .start_agent(&StartAgent {
            name: "asf-1".into(),
            pane_id: ws.pane_id.clone(),
            args: vec![],
            timeout_ms: 1,
        })
        .unwrap();
    assert_eq!(info.state, AgentState::Idle);
    assert!(info.interactive_ready);
    let h = handle("asf-1");
    let after = rt.prompt(&h, "go", &[AgentState::Working], 1).unwrap();
    assert_eq!(after.state, AgentState::Working);
    assert_eq!(rt.info(&h).unwrap().state, AgentState::Working);
    // a second runtime instance on the same file sees the same state (CLI processes share it)
    let rt2 = FakeRuntime::new(dir.path().join("fake.json"));
    assert_eq!(rt2.info(&h).unwrap().state, AgentState::Working);
    assert!(
        rt2.read(&h, 10).unwrap().contains("go"),
        "prompt text is echoed into the fake screen"
    );
    rt2.send_keys(&h, &["esc"]).unwrap();
    rt2.close_workspace("f:w1").unwrap();
    let log = rt2.log();
    let ops: Vec<&str> = log.iter().map(|e| e.op.as_str()).collect();
    assert_eq!(
        ops,
        [
            "health",
            "open_workspace",
            "start_agent",
            "prompt",
            "info",
            "info",
            "read",
            "send_keys",
            "close_workspace"
        ]
    );
    assert_eq!(log[3].args["text"], "go");
}

#[test]
fn script_drives_start_errors_and_states() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    // script: start fails with NotReady once, screen shows the trust prompt, then idle; later info says done
    rt.script(serde_json::json!({
        "start_agent": [{"error": "not_ready"}, {"state": "idle"}],
        "screen": "Quick safety check: Yes, I trust this folder",
        "info": [{"state": "working"}, {"state": "done", "session_id": "sess-1"}]
    }))
    .unwrap();
    let ws = rt
        .open_workspace(&OpenWorkspace {
            cwd: dir.path().to_path_buf(),
            label: "x".into(),
            env: vec![],
        })
        .unwrap();
    let start = StartAgent {
        name: "a".into(),
        pane_id: ws.pane_id,
        args: vec![],
        timeout_ms: 1,
    };
    assert!(matches!(
        rt.start_agent(&start).unwrap_err(),
        RuntimeError::NotReady(_)
    ));
    let h = handle("a");
    assert!(rt.read(&h, 5).unwrap().contains("trust this folder"));
    rt.send_keys(&h, &["down", "enter"]).unwrap();
    assert_eq!(rt.start_agent(&start).unwrap().state, AgentState::Idle);
    assert_eq!(rt.info(&h).unwrap().state, AgentState::Working);
    let done = rt.info(&h).unwrap();
    assert_eq!(done.state, AgentState::Done);
    assert_eq!(done.session_id.as_deref(), Some("sess-1"));
    assert_eq!(
        rt.info(&h).unwrap().state,
        AgentState::Done,
        "last scripted state sticks"
    );
    assert!(matches!(
        rt.info(&handle("ghost")).unwrap_err(),
        RuntimeError::NotFound(_)
    ));
}

#[test]
fn wait_returns_current_state_when_it_matches_and_times_out_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    let ws = rt
        .open_workspace(&OpenWorkspace {
            cwd: dir.path().to_path_buf(),
            label: "x".into(),
            env: vec![],
        })
        .unwrap();
    rt.start_agent(&StartAgent {
        name: "a".into(),
        pane_id: ws.pane_id,
        args: vec![],
        timeout_ms: 1,
    })
    .unwrap();
    let h = handle("a");
    assert_eq!(
        rt.wait(&h, &[AgentState::Idle], 10).unwrap().state,
        AgentState::Idle
    );
    assert!(matches!(
        rt.wait(&h, &[AgentState::Done], 10).unwrap_err(),
        RuntimeError::Timeout(_)
    ));
}

#[test]
fn script_can_make_prompt_stall_once() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "prompt": [{"error": "stalled"}] }))
        .unwrap();
    let ws = rt
        .open_workspace(&OpenWorkspace {
            cwd: dir.path().to_path_buf(),
            label: "x".into(),
            env: vec![],
        })
        .unwrap();
    rt.start_agent(&StartAgent {
        name: "a".into(),
        pane_id: ws.pane_id,
        args: vec![],
        timeout_ms: 1,
    })
    .unwrap();
    let h = handle("a");
    assert!(matches!(
        rt.prompt(&h, "go", &[AgentState::Working], 1).unwrap_err(),
        RuntimeError::Stalled(_)
    ));
    assert_eq!(
        rt.info(&h).unwrap().state,
        AgentState::Idle,
        "a stalled prompt leaves the agent idle"
    );
    // the text still landed in the input box: Enter submits it
    rt.send_keys(&h, &["enter"]).unwrap();
    assert_eq!(rt.info(&h).unwrap().state, AgentState::Working);
    assert_eq!(
        rt.prompt(&h, "again", &[AgentState::Working], 1).unwrap().state,
        AgentState::Working
    );
}

fn started(rt: &FakeRuntime, dir: &std::path::Path) -> AgentHandle {
    let ws = rt
        .open_workspace(&OpenWorkspace {
            cwd: dir.to_path_buf(),
            label: "x".into(),
            env: vec![],
        })
        .unwrap();
    rt.start_agent(&StartAgent {
        name: "a".into(),
        pane_id: ws.pane_id,
        args: vec![],
        timeout_ms: 1,
    })
    .unwrap();
    handle("a")
}

#[test]
fn script_can_make_prompt_time_out_with_the_text_still_unsent() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "prompt": [{"error": "timeout"}] }))
        .unwrap();
    let h = started(&rt, dir.path());
    let e = rt.prompt(&h, "go", &[AgentState::Working], 1).unwrap_err();
    assert!(matches!(e, RuntimeError::Timeout(_)), "{e:?}");
    assert_eq!(rt.info(&h).unwrap().state, AgentState::Idle);
    rt.send_keys(&h, &["enter"]).unwrap();
    assert_eq!(rt.info(&h).unwrap().state, AgentState::Working);
}

#[test]
fn script_can_swallow_the_first_enters_after_a_failed_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "prompt": [{"error": "stalled", "swallow_enter": 2}] }))
        .unwrap();
    let h = started(&rt, dir.path());
    assert!(matches!(
        rt.prompt(&h, "go", &[AgentState::Working], 1).unwrap_err(),
        RuntimeError::Stalled(_)
    ));
    for n in 1..=2 {
        rt.send_keys(&h, &["enter"]).unwrap();
        assert_eq!(
            rt.info(&h).unwrap().state,
            AgentState::Idle,
            "Enter #{n} is swallowed"
        );
    }
    rt.send_keys(&h, &["enter"]).unwrap();
    assert_eq!(
        rt.info(&h).unwrap().state,
        AgentState::Working,
        "the third Enter submits"
    );
}

#[test]
fn script_can_report_a_prompt_as_taken_while_the_text_stays_in_the_input_box() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "prompt": [{"unsent": true, "swallow_enter": 1}] }))
        .unwrap();
    let h = started(&rt, dir.path());
    let info = rt.prompt(&h, "go", &[AgentState::Working], 1).unwrap();
    assert_eq!(info.state, AgentState::Working, "the state says it was taken");
    let rule = "─".repeat(40);
    let boxed = format!("{rule}\n❯ go\n{rule}");
    assert_eq!(
        rt.read(&h, 10).unwrap(),
        boxed,
        "only the input box holds the text"
    );
    rt.send_keys(&h, &["enter"]).unwrap();
    assert_eq!(rt.read(&h, 10).unwrap(), boxed, "the first Enter is swallowed");
    rt.send_keys(&h, &["enter"]).unwrap();
    let screen = rt.read(&h, 10).unwrap();
    assert!(!screen.contains("❯ go"), "{screen}");
    assert!(
        screen.contains("> go"),
        "the text is in the history now: {screen}"
    );
}

#[test]
fn script_can_let_the_input_box_clear_by_itself_a_little_later() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "prompt": [{"unsent": true, "lag_ms": 150}] }))
        .unwrap();
    let h = started(&rt, dir.path());
    rt.prompt(&h, "go", &[AgentState::Working], 1).unwrap();
    assert!(rt.read(&h, 10).unwrap().contains("❯ go"));
    std::thread::sleep(std::time::Duration::from_millis(250));
    let screen = rt.read(&h, 10).unwrap();
    assert!(!screen.contains("❯ go") && screen.contains("> go"), "{screen}");
}

#[test]
fn a_working_agents_history_cannot_be_read_past_the_pane_but_its_screen_can() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    let screen: String = (1..=30).map(|n| format!("line {n}\n")).collect();
    rt.script(serde_json::json!({ "screen": screen, "rows": 24 }))
        .unwrap();
    let h = started(&rt, dir.path());
    assert_eq!(
        rt.read(&h, 60).unwrap().lines().count(),
        30,
        "idle: history scrolls"
    );

    rt.prompt(&h, "go", &[AgentState::Working], 1).unwrap();

    let refused = rt.read(&h, 25).unwrap_err().to_string();
    assert!(refused.contains("agent_not_idle"), "{refused}");
    assert!(rt.read(&h, 24).is_ok(), "no more lines than the pane has rows");
    let seen = rt.read_visible(&h).unwrap();
    assert_eq!(seen.lines().count(), 24, "{seen}");
    assert!(seen.ends_with("line 30"), "{seen}");
}

#[test]
fn script_can_make_the_screen_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "read_visible": [{"error": "no screen"}] }))
        .unwrap();
    let h = started(&rt, dir.path());
    assert!(rt.read_visible(&h).unwrap_err().to_string().contains("no screen"));
    assert!(rt.read_visible(&h).is_ok(), "the queue is used up");
}

#[test]
fn script_start_timeout_registers_the_agent_anyway() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "start_agent": [{"error": "timeout"}] }))
        .unwrap();
    let ws = rt
        .open_workspace(&OpenWorkspace {
            cwd: dir.path().to_path_buf(),
            label: "x".into(),
            env: vec![],
        })
        .unwrap();
    let e = rt
        .start_agent(&StartAgent {
            name: "a".into(),
            pane_id: ws.pane_id,
            args: vec![],
            timeout_ms: 1,
        })
        .unwrap_err();
    assert!(matches!(e, RuntimeError::Timeout(_)), "{e:?}");
    assert_eq!(rt.info(&handle("a")).unwrap().state, AgentState::Unknown);
}

/// The two behaviours `Worker::start`'s retry relies on, in one place: after a scripted start timeout
/// the agent can come up on its own (`info` script), or the dead workspace is closed and a fresh one
/// starts cleanly on the next, unscripted `start_agent`.
#[test]
fn start_timeout_then_idle_by_script_or_a_clean_restart_on_a_fresh_workspace() {
    let open = |rt: &FakeRuntime| {
        rt.open_workspace(&OpenWorkspace {
            cwd: std::env::temp_dir(),
            label: "x".into(),
            env: vec![],
        })
        .unwrap()
    };
    let start = |rt: &FakeRuntime, pane: &str| {
        rt.start_agent(&StartAgent {
            name: "a".into(),
            pane_id: pane.into(),
            args: vec![],
            timeout_ms: 1,
        })
    };

    // 1. state idle after the timeout: the scripted `info` is what a re-read sees
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "start_agent": [{"error": "timeout"}], "info": [{"state": "idle"}] }))
        .unwrap();
    let ws = open(&rt);
    assert!(matches!(
        start(&rt, &ws.pane_id).unwrap_err(),
        RuntimeError::Timeout(_)
    ));
    assert_eq!(rt.info(&handle("a")).unwrap().state, AgentState::Idle);

    // 2. first start times out, the workspace is closed and a second one starts cleanly
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "start_agent": [{"error": "timeout"}] }))
        .unwrap();
    let first = open(&rt);
    assert!(matches!(
        start(&rt, &first.pane_id).unwrap_err(),
        RuntimeError::Timeout(_)
    ));
    assert_eq!(rt.info(&handle("a")).unwrap().state, AgentState::Unknown);
    rt.close_workspace(&first.workspace_id).unwrap();
    assert!(
        matches!(rt.info(&handle("a")).unwrap_err(), RuntimeError::NotFound(_)),
        "closing the workspace drops the half-started agent"
    );
    let second = open(&rt);
    assert_ne!(second.workspace_id, first.workspace_id);
    assert_eq!(second.pane_id, "f:p2");
    let up = start(&rt, &second.pane_id).unwrap();
    assert_eq!(up.state, AgentState::Idle);
    assert!(up.interactive_ready);
    let starts: Vec<_> = rt.log().into_iter().filter(|e| e.op == "start_agent").collect();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[1].args["pane_id"], "f:p2");
}

#[test]
fn a_lagging_submission_shows_up_as_working_only_after_the_lag() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "prompt": [{"error": "stalled", "lag_ms": 400}] }))
        .unwrap();
    let h = started(&rt, dir.path());
    assert!(matches!(
        rt.prompt(&h, "go", &[AgentState::Working], 1).unwrap_err(),
        RuntimeError::Stalled(_)
    ));
    assert_eq!(
        rt.info(&h).unwrap().state,
        AgentState::Idle,
        "the runtime does not know yet"
    );
    // a wait shorter than the lag gives up, a longer one sees the change
    let t = std::time::Instant::now();
    assert!(matches!(
        rt.wait(&h, &[AgentState::Working], 50).unwrap_err(),
        RuntimeError::Timeout(_)
    ));
    assert!(
        t.elapsed() < std::time::Duration::from_millis(300),
        "the short wait ends at its own timeout"
    );
    let up = rt.wait(&h, &[AgentState::Working], 5_000).unwrap();
    assert_eq!(up.state, AgentState::Working);
    assert!(
        t.elapsed() >= std::time::Duration::from_millis(300),
        "it really waited for the lag"
    );
    // the submission had gone through: an extra Enter changes nothing
    rt.send_keys(&h, &["enter"]).unwrap();
    assert_eq!(rt.info(&h).unwrap().state, AgentState::Working);
}

#[test]
fn an_enter_can_take_effect_late() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "prompt": [{"error": "timeout", "enter_lag_ms": 300}] }))
        .unwrap();
    let h = started(&rt, dir.path());
    assert!(rt.prompt(&h, "go", &[AgentState::Working], 1).is_err());
    // nothing pending yet, so a wait answers at once
    let t = std::time::Instant::now();
    assert!(rt.wait(&h, &[AgentState::Working], 5_000).is_err());
    assert!(t.elapsed() < std::time::Duration::from_millis(200));
    rt.send_keys(&h, &["enter"]).unwrap();
    assert_eq!(rt.info(&h).unwrap().state, AgentState::Idle, "late, not instant");
    assert_eq!(
        rt.wait(&h, &[AgentState::Working], 5_000).unwrap().state,
        AgentState::Working
    );
}

#[test]
fn script_can_refuse_the_start_because_the_pane_shell_is_not_ready() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    rt.script(serde_json::json!({ "start_agent": [{"error": "pane_busy"}] }))
        .unwrap();
    let ws = rt
        .open_workspace(&OpenWorkspace {
            cwd: dir.path().to_path_buf(),
            label: "x".into(),
            env: vec![],
        })
        .unwrap();
    let start = StartAgent {
        name: "a".into(),
        pane_id: ws.pane_id,
        args: vec![],
        timeout_ms: 1,
    };
    let e = rt.start_agent(&start).unwrap_err();
    assert!(
        matches!(&e, RuntimeError::Protocol(m) if m.contains("agent_pane_busy")),
        "{e:?}"
    );
    assert!(
        matches!(rt.info(&handle("a")).unwrap_err(), RuntimeError::NotFound(_)),
        "a refused start registers no agent"
    );
    assert_eq!(
        rt.start_agent(&start).unwrap().state,
        AgentState::Idle,
        "the next try works"
    );
}

#[test]
fn the_fake_logs_what_the_loop_host_is_asked_and_can_be_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let rt = FakeRuntime::new(dir.path().join("fake.json"));
    let open = OpenWorkspace {
        cwd: dir.path().to_path_buf(),
        label: "klobuk loop: demo".into(),
        env: vec![],
    };
    rt.script(serde_json::json!({ "open_workspace": [{"error": "unavailable"}] }))
        .unwrap();
    assert!(matches!(rt.open_workspace(&open), Err(RuntimeError::Io(_))));
    let ws = rt.open_workspace(&open).unwrap();
    rt.run_in_pane(&ws.pane_id, "klobuk", &["serve", "--dispatch"])
        .unwrap();
    rt.focus_workspace(&ws.workspace_id).unwrap();
    assert!(matches!(
        rt.focus_workspace("f:w99"),
        Err(RuntimeError::NotFound(_))
    ));
    let log = rt.log();
    let run = log.iter().find(|e| e.op == "run_in_pane").unwrap();
    assert_eq!(run.args["program"], "klobuk");
    assert_eq!(run.args["args"], serde_json::json!(["serve", "--dispatch"]));
}
