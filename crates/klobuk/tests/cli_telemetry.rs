//! `klobuk serve --log-format`: the lines of the loop, in text and in JSON.

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::Repo;
use klobuk_core::{
    CommentType, GateResult, IssueStore, IssueType, NewComment, NewEvent, NewIssue, NewRun, NewValidation,
    RunPatch, RunState, Status, ValidationKind,
};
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

// ---- OTLP ----

/// What the receiver does with a request.
#[derive(Clone, Copy, PartialEq)]
enum Answer {
    Accept,
    /// Every request with this status.
    Refuse(u16),
    /// Logs that hold this text are refused as bad data, the rest is taken.
    RefuseHolding(&'static str),
    /// Logs of more than one record are refused as too large.
    OneAtATime,
    /// Reads the request and never answers.
    Hang,
}

#[derive(Clone)]
struct Request {
    path: String,
    headers: String,
    body: Value,
    /// Whether the receiver took it.
    taken: bool,
}

/// A local OTLP/HTTP receiver that keeps what it gets.
struct Receiver {
    url: String,
    connections: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl Receiver {
    fn start(answer: Answer) -> Receiver {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let receiver = Receiver {
            url: format!("http://{}", listener.local_addr().unwrap()),
            connections: Arc::default(),
            requests: Arc::default(),
        };
        let (connections, requests) = (receiver.connections.clone(), receiver.requests.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                connections.fetch_add(1, Ordering::SeqCst);
                let requests = requests.clone();
                std::thread::spawn(move || serve_one(stream, answer, &requests));
            }
        });
        receiver
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn bodies(&self, path: &str) -> Vec<Value> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|r| r.path == path)
            .map(|r| r.body.clone())
            .collect()
    }

    /// Every log record received, oldest request first.
    fn logs(&self) -> Vec<Value> {
        self.bodies("/v1/logs").iter().flat_map(records_of).collect()
    }

    /// The kinds of the events in the log requests that were taken.
    fn taken_kinds(&self) -> Vec<String> {
        let requests = self.requests.lock().unwrap();
        let taken = requests.iter().filter(|r| r.taken && r.path == "/v1/logs");
        kinds_of(&taken.flat_map(|r| records_of(&r.body)).collect::<Vec<_>>())
    }

    /// The data points of the metric `name`, of the newest request that has it.
    fn points(&self, name: &str) -> Vec<Value> {
        for body in self.bodies("/v1/metrics").iter().rev() {
            for resource in list(&body["resourceMetrics"]) {
                for scope in list(&resource["scopeMetrics"]) {
                    for metric in list(&scope["metrics"]) {
                        if metric["name"] == name {
                            let data = ["sum", "gauge", "histogram"]
                                .iter()
                                .find_map(|k| metric.get(*k))
                                .unwrap();
                            return list(&data["dataPoints"]);
                        }
                    }
                }
            }
        }
        Vec::new()
    }
}

fn records_of(body: &Value) -> Vec<Value> {
    list(&body["resourceLogs"])
        .iter()
        .flat_map(|resource| list(&resource["scopeLogs"]))
        .flat_map(|scope| list(&scope["logRecords"]))
        .collect()
}

fn list(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn serve_one(stream: TcpStream, answer: Answer, requests: &Mutex<Vec<Request>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut writer = stream;
    loop {
        let mut start = String::new();
        if reader.read_line(&mut start).unwrap_or(0) == 0 {
            return;
        }
        let path = start.split_whitespace().nth(1).unwrap_or_default().to_string();
        let mut headers = String::new();
        let mut length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                break;
            }
            let lower = line.to_ascii_lowercase();
            if let Some(n) = lower.strip_prefix("content-length:") {
                length = n.trim().parse().unwrap_or(0);
            }
            headers.push_str(&line);
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let status = match answer {
            Answer::Accept => 200,
            Answer::Refuse(status) => status,
            Answer::RefuseHolding(text) if path == "/v1/logs" && body.to_string().contains(text) => 400,
            Answer::OneAtATime if records_of(&body).len() > 1 => 413,
            Answer::RefuseHolding(_) | Answer::OneAtATime => 200,
            Answer::Hang => 0,
        };
        let taken = status == 200;
        requests.lock().unwrap().push(Request {
            path,
            headers,
            body,
            taken,
        });
        if status == 0 {
            std::thread::sleep(Duration::from_secs(600));
            return;
        }
        let _ = write!(
            writer,
            "HTTP/1.1 {status} Answer\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{{}}"
        );
    }
}

/// The attributes of a record, a data point or a resource, by key.
fn attributes(of: &Value) -> BTreeMap<String, String> {
    list(&of["attributes"])
        .iter()
        .map(|a| {
            let value = &a["value"];
            let text = ["stringValue", "intValue", "doubleValue", "boolValue"]
                .iter()
                .find_map(|k| value.get(*k))
                .map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string))
                .unwrap_or_else(|| value.to_string());
            (a["key"].as_str().unwrap().to_string(), text)
        })
        .collect()
}

fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// The number of a data point: `asDouble`, `asInt`, or the sum of a histogram.
fn number(point: &Value) -> f64 {
    ["asDouble", "asInt", "sum"]
        .iter()
        .find_map(|k| point.get(*k))
        .and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()))
        .unwrap_or_else(|| panic!("no number: {point}"))
}

/// The point of `name` with exactly the labels `pairs`.
fn point(receiver: &Receiver, name: &str, pairs: &[(&str, &str)]) -> Value {
    let points = receiver.points(name);
    points
        .iter()
        .find(|p| attributes(p) == labels(pairs))
        .unwrap_or_else(|| panic!("{name} {pairs:?}: {points:?}"))
        .clone()
}

fn kinds_of(records: &[Value]) -> Vec<String> {
    records
        .iter()
        .filter_map(|r| attributes(r).get("klobuk.event.kind").cloned())
        .collect()
}

/// The records of events, which carry a kind; the others are messages of the loop.
fn event_records(receiver: &Receiver) -> Vec<Value> {
    receiver
        .logs()
        .into_iter()
        .filter(|r| attributes(r).contains_key("klobuk.event.kind"))
        .collect()
}

fn telemetry_on(r: &Repo, content: bool) {
    r.set_config("telemetry.enabled", "true");
    r.set_config("telemetry.include_content", &content.to_string());
}

/// `klobuk` with no `OTEL_*` of the real environment and with `env`.
fn otel(r: &Repo, env: &[(&str, &str)]) -> Command {
    let mut c = r.klobuk();
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("OTEL_") {
            c.env_remove(name);
        }
    }
    c.env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json");
    c.envs(env.iter().copied());
    c
}

fn once(r: &Repo, env: &[(&str, &str)]) -> Output {
    let out = otel(r, env).args(["serve", "--once"]).output().unwrap();
    assert!(out.status.success(), "{}", both(&out));
    out
}

fn both(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A repository whose loop only waits for the owner, so `--until-done` runs to its tick limit.
fn park(r: &Repo) {
    let task: klobuk_core::IssueId = r.create_issue("Oil the gate", &[]).parse().unwrap();
    r.store()
        .add_comment(&NewComment {
            issue_id: task.clone(),
            author: format!("agent:{task}"),
            kind: CommentType::Question,
            to_lane: "human".into(),
            body: "Which oil?".into(),
            reply_to: None,
        })
        .unwrap();
}

fn to(receiver: &Receiver) -> Vec<(&str, &str)> {
    vec![("OTEL_EXPORTER_OTLP_ENDPOINT", receiver.url.as_str())]
}

#[test]
fn with_telemetry_off_no_connection_is_opened() {
    let r = Repo::initialised();
    let receiver = Receiver::start(Answer::Accept);
    once(&r, &to(&receiver));
    append(&r, "made.up", json!({}));
    once(&r, &to(&receiver));
    assert_eq!(receiver.connections(), 0);
}

#[test]
fn the_logs_start_at_the_current_event_and_carry_only_listed_fields() {
    let r = Repo::initialised();
    telemetry_on(&r, false);
    let receiver = Receiver::start(Answer::Accept);
    append(&r, "claim.taken", json!({ "worker": "asf-1" }));
    once(&r, &to(&receiver));
    assert!(!kinds_of(&receiver.logs()).contains(&"claim.taken".to_string()));

    append(
        &r,
        "run.stop",
        json!({ "stop_hook_active": true, "last_assistant_message": "SECRET TEXT" }),
    );
    append(&r, "made.up", json!({ "note": "SECRET TEXT" }));
    once(&r, &to(&receiver));

    let records = event_records(&receiver);
    assert_eq!(kinds_of(&records), ["run.stop", "made.up"], "{records:?}");
    let stop = attributes(&records[0]);
    assert_eq!(stop["klobuk.issue"], "asf-1");
    assert_eq!(stop["klobuk.run"], "run-1");
    assert_eq!(stop["klobuk.field.stop_hook_active"], "true");
    let seq: u64 = stop["klobuk.event.seq"].parse().unwrap();
    assert_eq!(attributes(&records[1])["klobuk.event.seq"], (seq + 1).to_string());
    assert_eq!(records[0]["severityText"], "info");
    for record in receiver.logs() {
        assert!(!record.to_string().contains("SECRET"), "{record}");
        // without `include_content` a message goes out without its text
        let event = attributes(&record).contains_key("klobuk.event.kind");
        assert_eq!(record["body"].is_null(), !event, "{record}");
    }
    let resource = attributes(&receiver.bodies("/v1/logs")[0]["resourceLogs"][0]["resource"]);
    assert_eq!(resource["service.name"], "klobuk");
    assert_eq!(resource["service.version"], env!("CARGO_PKG_VERSION"));
    assert!(!resource["service.instance.id"].is_empty());
    let name = r.path().file_name().unwrap().to_string_lossy();
    assert_eq!(resource["vcs.repository.name"], name);
}

#[test]
fn content_goes_out_filtered_and_stays_in_without_a_working_filter() {
    let r = Repo::initialised();
    telemetry_on(&r, true);
    let receiver = Receiver::start(Answer::Accept);
    let private = r.path().join("private.toml");
    std::fs::write(&private, "watch = [\"zelda\"]\n").unwrap();
    let mut env = to(&receiver);
    env.push((common::ENV_PRIVATE_FILE, private.to_str().unwrap()));
    once(&r, &env);

    append(
        &r,
        "run.stop",
        json!({ "last_assistant_message": "asked Zelda, see /home/anna/notes.md", "surprise": "SURPRISE" }),
    );
    append(&r, "made.up", json!({ "note": "SURPRISE" }));
    once(&r, &env);
    let records = event_records(&receiver);
    let stop = attributes(&records[0]);
    assert_eq!(
        stop["klobuk.content.last_assistant_message"],
        "asked [redacted], see ~/notes.md"
    );
    assert!(!format!("{records:?}").contains("SURPRISE"), "{records:?}");

    std::fs::write(&private, "watch = [").unwrap();
    append(
        &r,
        "run.stop",
        json!({ "last_assistant_message": "BROKEN FILTER" }),
    );
    once(&r, &env);
    let records = event_records(&receiver);
    assert_eq!(kinds_of(&records).last().unwrap(), "run.stop");
    assert!(!format!("{records:?}").contains("BROKEN FILTER"), "{records:?}");
}

#[test]
fn every_metric_arrives_with_its_values_and_labels() {
    let r = Repo::initialised();
    telemetry_on(&r, false);
    let receiver = Receiver::start(Answer::Accept);
    let task = r.create_issue("Sweep the yard", &[]);
    let limits = |used: f64| json!({ "used_percentage": used, "resets_at": 4_102_444_800_i64, "observed_at": 1_800_000_000_i64 });
    std::fs::write(
        r.path().join("limits.json"),
        json!({ "five_hour": limits(42.0), "seven_day": limits(7.0) }).to_string(),
    )
    .unwrap();
    once(&r, &to(&receiver));

    let store = r.store();
    let task_id: klobuk_core::IssueId = task.parse().unwrap();
    let review = store
        .create_issue(&NewIssue {
            title: format!("Review {task}: Sweep the yard"),
            kind: IssueType::Review,
            parent_id: Some(task_id.clone()),
            status: Status::Backlog,
            ..NewIssue::default()
        })
        .unwrap();
    for (issue, state, cost) in [
        (&task_id, RunState::Succeeded, 1.5),
        (&review.id, RunState::Failed, 0.25),
    ] {
        let run = store
            .create_run(&NewRun {
                issue_id: issue.clone(),
                runtime: "herdr".into(),
                worktree: "wt".into(),
                branch: "feat/x".into(),
                base_sha: "abc".into(),
                budget_usd: None,
            })
            .unwrap();
        let started =
            time::OffsetDateTime::parse(&run.started_at, &time::format_description::well_known::Rfc3339)
                .unwrap();
        let finished = (started + time::Duration::seconds(120))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        store
            .update_run(
                &run.id,
                &RunPatch {
                    state: Some(state),
                    cost_usd: Some(cost),
                    finished_at: Some(finished),
                    ..RunPatch::default()
                },
            )
            .unwrap();
    }
    let gate = |name: &str, ok: bool, duration_ms: u64| GateResult {
        name: name.into(),
        ok,
        exit_code: Some(i32::from(!ok)),
        duration_ms,
        tail: "SECRET TEXT".into(),
        attempts: 1,
    };
    store
        .record_validation(&NewValidation {
            issue_id: task_id.clone(),
            run_id: None,
            kind: ValidationKind::Verify,
            attempt: None,
            head: None,
            started_at: "2026-01-15T10:00:00Z".into(),
            ok: false,
            note: None,
            gates: vec![gate("fmt", true, 2_000), gate("test", false, 90_000)],
        })
        .unwrap();
    let comment = |author: String, to: &klobuk_core::IssueId, kind, body: &str| {
        store
            .add_comment(&NewComment {
                issue_id: to.clone(),
                author,
                kind,
                to_lane: "human".into(),
                body: body.into(),
                reply_to: None,
            })
            .unwrap();
    };
    comment(
        format!("agent:{}", review.id),
        &task_id,
        CommentType::Decision,
        "approve\nRan: none",
    );
    comment(
        format!("agent:{task}"),
        &task_id,
        CommentType::Question,
        "Which broom?",
    );
    drop(store);
    once(&r, &to(&receiver));

    let worker = [("role", "worker"), ("result", "succeeded")];
    let reviewer = [("role", "reviewer"), ("result", "failed")];
    assert_eq!(number(&point(&receiver, "klobuk.run.cost", &worker)), 1.5);
    assert_eq!(number(&point(&receiver, "klobuk.run.cost", &reviewer)), 0.25);
    assert_eq!(number(&point(&receiver, "klobuk.run.duration", &worker)), 120.0);
    let fmt = [("gate", "fmt"), ("stage", "verify"), ("result", "pass")];
    let test = [("gate", "test"), ("stage", "verify"), ("result", "fail")];
    assert_eq!(number(&point(&receiver, "klobuk.gate.duration", &fmt)), 2.0);
    assert_eq!(number(&point(&receiver, "klobuk.gate.duration", &test)), 90.0);
    let approve = [("verdict", "approve")];
    assert_eq!(number(&point(&receiver, "klobuk.review.verdicts", &approve)), 1.0);
    assert_eq!(number(&point(&receiver, "klobuk.workers.active", &[])), 0.0);
    assert_eq!(number(&point(&receiver, "klobuk.queue.size", &[])), 0.0);
    // the question, and the failed run of the reviewer
    assert_eq!(number(&point(&receiver, "klobuk.waiting_for_owner", &[])), 2.0);
    for (window, used) in [("five_hour", 42.0), ("weekly", 7.0)] {
        let p = point(&receiver, "klobuk.limit.used", &[("window", window)]);
        assert_eq!(number(&p), used);
    }
    for body in receiver.bodies("/v1/metrics") {
        let text = body.to_string();
        assert!(!text.contains(&task) && !text.contains("SECRET"), "{text}");
    }
}

#[test]
fn a_kind_of_data_goes_out_only_with_an_address_and_an_exporter() {
    let r = Repo::initialised();
    telemetry_on(&r, false);
    let receiver = Receiver::start(Answer::Accept);
    let traces = format!("{}/v1/traces", receiver.url);
    let only_traces = [("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", traces.as_str())];
    once(&r, &only_traces);
    append(&r, "made.up", json!({}));
    once(&r, &only_traces);
    assert_eq!(receiver.connections(), 0);

    let mut env = to(&receiver);
    env.push(("OTEL_LOGS_EXPORTER", "none"));
    once(&r, &env);
    append(&r, "made.up", json!({}));
    once(&r, &env);
    assert!(receiver.bodies("/v1/logs").is_empty());
    assert!(!receiver.bodies("/v1/metrics").is_empty());
}

#[test]
fn what_could_not_be_sent_goes_out_after_a_restart() {
    let r = Repo::initialised();
    telemetry_on(&r, false);
    // failures that can pass: the receiver is in trouble, or the key or the address is wrong
    for status in [500, 503, 401, 404] {
        let down = Receiver::start(Answer::Refuse(status));
        once(&r, &to(&down));
        append(&r, "made.up", json!({}));
        once(&r, &to(&down));

        let up = Receiver::start(Answer::Accept);
        once(&r, &to(&up));
        assert!(
            kinds_of(&up.logs()).contains(&"made.up".to_string()),
            "{status}: {:?}",
            up.logs()
        );
    }
}

#[test]
fn what_the_receiver_refuses_for_good_is_left_behind() {
    let r = Repo::initialised();
    telemetry_on(&r, false);
    let receiver = Receiver::start(Answer::RefuseHolding("made.old"));
    once(&r, &to(&receiver));
    for kind in ["made.first", "made.old", "made.last"] {
        append(&r, kind, json!({}));
    }
    let out = once(&r, &to(&receiver));

    assert_eq!(receiver.taken_kinds(), ["made.first", "made.last"]);
    let text = both(&out);
    assert_eq!(text.matches("is left behind").count(), 1, "{text}");
    assert!(!text.contains("keeps trying"), "{text}");
    // and it is not asked again
    let next = Receiver::start(Answer::Accept);
    once(&r, &to(&next));
    assert!(kinds_of(&next.logs()).is_empty(), "{:?}", next.logs());
}

#[test]
fn a_page_that_is_too_large_goes_out_in_parts() {
    let r = Repo::initialised();
    telemetry_on(&r, false);
    let receiver = Receiver::start(Answer::OneAtATime);
    once(&r, &to(&receiver));
    for kind in ["made.a", "made.b", "made.c"] {
        append(&r, kind, json!({}));
    }
    let out = once(&r, &to(&receiver));

    assert_eq!(receiver.taken_kinds(), ["made.a", "made.b", "made.c"]);
    assert!(!both(&out).contains("left behind"), "{}", both(&out));
}

#[test]
fn a_receiver_that_hangs_holds_the_stop_for_a_few_seconds_only() {
    let r = Repo::initialised();
    telemetry_on(&r, false);
    let receiver = Receiver::start(Answer::Hang);
    let mut env = to(&receiver);
    env.push(("OTEL_EXPORTER_OTLP_TIMEOUT", "600000"));
    park(&r);
    once(&r, &env);
    append(&r, "made.up", json!({}));

    let started = Instant::now();
    let mut c = otel(&r, &env);
    c.args(["serve", "--until-done", "--max-ticks", "3", "--interval", "1"]);
    let out = c.output().unwrap();
    let took = started.elapsed();
    assert!(receiver.connections() > 0, "{}", both(&out));
    // 2 s of ticks, at most 5 s for the data and a wide margin for a loaded machine
    assert!(took < Duration::from_secs(120), "{took:?}");
}

#[test]
fn a_receiver_that_is_down_is_warned_about_once_and_the_key_is_never_shown() {
    let r = Repo::initialised();
    telemetry_on(&r, false);
    let receiver = Receiver::start(Answer::Refuse(500));
    let mut env = to(&receiver);
    env.push((
        "OTEL_EXPORTER_OTLP_HEADERS",
        "authorization=Bearer INVENTED-KEY-123",
    ));
    env.push(("OTEL_METRIC_EXPORT_INTERVAL", "500"));
    park(&r);
    once(&r, &env);
    append(&r, "made.up", json!({}));

    let mut c = otel(&r, &env);
    c.args(["serve", "--until-done", "--max-ticks", "8", "--interval", "1"]);
    let out = c.output().unwrap();
    let text = both(&out);
    assert_eq!(text.matches("cannot send logs").count(), 1, "{text}");
    assert_eq!(text.matches("cannot send metrics").count(), 1, "{text}");
    assert!(!text.contains("INVENTED-KEY"), "{text}");
    let requests = receiver.requests.lock().unwrap();
    assert!(requests.iter().any(|r| r.headers.contains("INVENTED-KEY-123")));
    drop(requests);
    for file in std::fs::read_dir(r.path().join(".factory/runs")).unwrap() {
        let path = file.unwrap().path();
        let kept = std::fs::read(&path).unwrap_or_default();
        assert!(!String::from_utf8_lossy(&kept).contains("INVENTED-KEY"));
    }
}

#[test]
fn the_text_output_sends_its_start_and_its_summary_too() {
    let r = Repo::initialised();
    telemetry_on(&r, true);
    let receiver = Receiver::start(Answer::Accept);
    let out = otel(&r, &to(&receiver)).args(UNTIL_DONE).output().unwrap();
    assert!(out.status.success(), "{}", both(&out));
    let bodies: Vec<String> = receiver.logs().iter().map(|r| r["body"].to_string()).collect();
    for said in ["every 1s", "serve stopped: all_done"] {
        assert!(bodies.iter().any(|b| b.contains(said)), "{said}: {bodies:?}");
    }
}

#[test]
fn protobuf_is_what_goes_out_without_a_protocol_variable() {
    let r = Repo::initialised();
    telemetry_on(&r, false);
    let receiver = Receiver::start(Answer::Accept);
    for _ in 0..2 {
        let mut c = otel(&r, &to(&receiver));
        c.env_remove("OTEL_EXPORTER_OTLP_PROTOCOL");
        let out = c.args(UNTIL_DONE).output().unwrap();
        assert!(out.status.success(), "{}", both(&out));
        append(&r, "made.up", json!({}));
    }
    let requests = receiver.requests.lock().unwrap();
    for path in ["/v1/logs", "/v1/metrics"] {
        assert!(
            requests
                .iter()
                .any(|r| r.path == path && r.headers.to_ascii_lowercase().contains("application/x-protobuf")),
            "{path}"
        );
    }
}

#[test]
fn a_run_that_is_sent_back_counts_as_one_run() {
    let r = Repo::initialised();
    telemetry_on(&r, false);
    let task: klobuk_core::IssueId = r.create_issue("Sweep the yard", &[]).parse().unwrap();
    let first = Receiver::start(Answer::Accept);
    once(&r, &to(&first));
    let store = r.store();
    let run = store
        .create_run(&NewRun {
            issue_id: task,
            runtime: "herdr".into(),
            worktree: "wt".into(),
            branch: "feat/x".into(),
            base_sha: "abc".into(),
            budget_usd: None,
        })
        .unwrap();
    let rfc = &time::format_description::well_known::Rfc3339;
    let started = time::OffsetDateTime::parse(&run.started_at, rfc).unwrap();
    let end = |minutes: i64, cost: f64| {
        let finished = (started + time::Duration::minutes(minutes)).format(rfc).unwrap();
        store
            .update_run(
                &run.id,
                &RunPatch {
                    state: Some(RunState::Succeeded),
                    cost_usd: Some(cost),
                    finished_at: Some(finished),
                    ..RunPatch::default()
                },
            )
            .unwrap();
    };
    let sent_back = || {
        store
            .update_run(
                &run.id,
                &RunPatch {
                    state: Some(RunState::Working),
                    ..RunPatch::default()
                },
            )
            .unwrap();
    };
    let labels = [("role", "worker"), ("result", "succeeded")];

    end(40, 1.0);
    once(&r, &to(&first));
    let duration = point(&first, "klobuk.run.duration", &labels);
    assert_eq!(number(&duration), 2400.0);

    // ends again twice: the first time seen by one loop, the second by the same one
    sent_back();
    end(100, 3.0);
    sent_back();
    end(130, 3.5);
    let second = Receiver::start(Answer::Accept);
    once(&r, &to(&second));
    assert!(
        second.points("klobuk.run.duration").is_empty(),
        "{:?}",
        second.points("klobuk.run.duration")
    );
    assert_eq!(number(&point(&second, "klobuk.run.cost", &labels)), 2.5);
}
