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
    CommentType, GateResult, IssueStore, IssueType, MergePatch, MergeState, NewComment, NewEvent, NewIssue,
    NewRun, NewValidation, PermissionAnswer, RunPatch, RunState, Status, ValidationKind,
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
        skipped: None,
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
            gates: vec![
                gate("fmt", true, 2_000),
                GateResult::skipped("web", "no changed file matches its paths: web/**"),
                gate("test", false, 90_000),
            ],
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
        // a skipped gate is no measurement: neither a pass nor a fail
        assert!(!text.contains("\"web\""), "{text}");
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

// ---- traces ----

/// Minute `n` of the invented day the stories happen on.
fn minute(n: i64) -> String {
    format!("2026-01-15T{:02}:{:02}:00Z", 10 + n / 60, n % 60)
}

/// Every span received, oldest request first.
fn spans(receiver: &Receiver) -> Vec<Value> {
    receiver
        .bodies("/v1/traces")
        .iter()
        .flat_map(|body| list(&body["resourceSpans"]))
        .flat_map(|resource| list(&resource["scopeSpans"]))
        .flat_map(|scope| list(&scope["spans"]))
        .collect()
}

/// The minute of the story a time of a span stands for.
fn minute_of(span: &Value, field: &str) -> i64 {
    let nanos: i128 = span[field].as_str().unwrap().parse().unwrap();
    let start =
        time::OffsetDateTime::parse(&minute(0), &time::format_description::well_known::Rfc3339).unwrap();
    ((nanos - start.unix_timestamp_nanos()) / 60_000_000_000) as i64
}

/// Name, first and last minute of every span, in the order they started, the longer one first.
fn timeline(spans: &[Value]) -> Vec<(String, i64, i64)> {
    let mut all: Vec<_> = spans
        .iter()
        .map(|s| {
            (
                minute_of(s, "startTimeUnixNano"),
                minute_of(s, "endTimeUnixNano"),
                s["name"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    all.sort_by_key(|(from, to, name)| (*from, std::cmp::Reverse(*to), name.clone()));
    all.into_iter().map(|(from, to, name)| (name, from, to)).collect()
}

fn named<'a>(spans: &'a [Value], name: &str) -> Vec<&'a Value> {
    let mut found: Vec<_> = spans.iter().filter(|s| s["name"] == name).collect();
    found.sort_by_key(|s| minute_of(s, "startTimeUnixNano"));
    found
}

/// What the loop, the worker and the reviewer write of one task, with times of its own.
struct Story<'a> {
    r: &'a Repo,
    store: klobuk_store::SqliteStore,
    task: klobuk_core::IssueId,
    /// The newest event that has its time.
    stamped: std::cell::Cell<i64>,
}

impl<'a> Story<'a> {
    fn new(r: &'a Repo, title: &str) -> Story<'a> {
        let mut story = Story {
            r,
            store: r.store(),
            task: "asf-1".parse().unwrap(),
            stamped: Default::default(),
        };
        story.skip();
        story.task = r.create_issue(title, &[]).parse().unwrap();
        story.at(0);
        story
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.r.path().join(".factory/factory.db")).unwrap()
    }

    /// What is there now keeps its time: a loop knows its position by it.
    fn skip(&self) {
        let newest = self
            .sql()
            .query_row("SELECT coalesce(max(seq), 0) FROM events", [], |row| row.get(0))
            .unwrap();
        self.stamped.set(newest);
    }

    /// Gives what was written since the last call the time of minute `n`.
    fn at(&self, n: i64) {
        let sql = self.sql();
        sql.execute(
            "UPDATE events SET ts = ?1 WHERE seq > ?2",
            rusqlite::params![minute(n), self.stamped.get()],
        )
        .unwrap();
        self.skip();
    }

    fn run_of(&self, n: i64, issue: &klobuk_core::IssueId) -> String {
        let run = self
            .store
            .create_run(&NewRun {
                issue_id: issue.clone(),
                runtime: "herdr".into(),
                worktree: "wt".into(),
                branch: "feat/x".into(),
                base_sha: "abc".into(),
                budget_usd: None,
            })
            .unwrap();
        self.at(n);
        run.id
    }

    fn state(&self, n: i64, run: &str, state: RunState, cost: Option<f64>) {
        self.store
            .update_run(
                run,
                &RunPatch {
                    state: Some(state),
                    cost_usd: cost,
                    exit_reason: (state == RunState::Succeeded).then(|| "SECRET REASON".into()),
                    ..RunPatch::default()
                },
            )
            .unwrap();
        self.at(n);
    }

    fn event(&self, n: i64, kind: &str, run: &str, payload: Value) {
        self.store
            .append_event(&NewEvent {
                kind: kind.into(),
                issue_id: Some(self.task.clone()),
                run_id: Some(run.into()),
                actor: Some("orchestrator".into()),
                payload,
            })
            .unwrap();
        self.at(n);
    }

    /// Records a validation of `gates` (name, minutes, passed); one with no minutes was skipped.
    fn gates(&self, from: i64, to: i64, run: &str, kind: ValidationKind, gates: &[(&str, u64, bool)]) {
        let gates: Vec<GateResult> = gates
            .iter()
            .map(|(name, minutes, ok)| match minutes {
                0 => GateResult::skipped(name, "no changed file matches its paths: web/**"),
                _ => GateResult {
                    name: (*name).into(),
                    ok: *ok,
                    exit_code: Some(i32::from(!ok)),
                    duration_ms: minutes * 60_000,
                    tail: "SECRET TAIL".into(),
                    attempts: 1,
                    skipped: None,
                },
            })
            .collect();
        let v = self
            .store
            .record_validation(&NewValidation {
                issue_id: self.task.clone(),
                run_id: Some(run.into()),
                kind,
                attempt: None,
                head: None,
                started_at: minute(from),
                ok: !gates.iter().any(GateResult::failed),
                note: None,
                gates,
            })
            .unwrap();
        self.sql()
            .execute(
                "UPDATE validations SET finished_at = ?1 WHERE id = ?2",
                rusqlite::params![minute(to), v.id],
            )
            .unwrap();
        self.at(to);
    }

    fn merge_to(&self, n: i64, item: i64, state: MergeState) {
        self.store
            .update_merge(
                item,
                &MergePatch {
                    state: Some(state),
                    ..MergePatch::default()
                },
            )
            .unwrap();
        self.at(n);
    }

    /// A reviewer's own issue and run, from minute `from` to minute `to`.
    fn review(&self, run: &str, round: i64, from: i64, to: i64, cost: f64) {
        self.event(
            from,
            "merge.review_started",
            run,
            json!({ "after_comment": 0, "round": round }),
        );
        let review = self
            .store
            .create_issue(&NewIssue {
                title: format!("Review {} round {round}", self.task),
                kind: IssueType::Review,
                parent_id: Some(self.task.clone()),
                status: Status::Backlog,
                ..NewIssue::default()
            })
            .unwrap();
        self.at(from);
        let reviewer = self.run_of(from, &review.id);
        self.state(from, &reviewer, RunState::Working, None);
        self.state(to, &reviewer, RunState::Succeeded, Some(cost));
    }

    /// The first half of a task that is sent back once: minutes 1 to 20. Returns the run and the
    /// queue item, which is left `failed`.
    fn sent_back(&self) -> (String, i64) {
        let run = self.run_of(1, &self.task);
        self.state(2, &run, RunState::Working, None);
        self.state(3, &run, RunState::Blocked, None);
        self.state(5, &run, RunState::Working, None);
        self.state(8, &run, RunState::Verifying, Some(1.0));
        self.gates(
            8,
            10,
            &run,
            ValidationKind::Verify,
            // the skipped one gets no span of its own
            &[("fmt", 1, true), ("web", 0, false), ("test", 1, true)],
        );
        self.state(10, &run, RunState::Succeeded, None);
        let item = self
            .store
            .enqueue_merge(&self.task, Some(&run), "feat/x")
            .unwrap()
            .id;
        self.at(11);
        self.merge_to(12, item, MergeState::Gating);
        self.gates(12, 13, &run, ValidationKind::Merge, &[("test", 1, true)]);
        self.merge_to(13, item, MergeState::Reviewing);
        self.review(&run, 1, 14, 18, 0.25);
        self.merge_to(19, item, MergeState::Failed);
        (run, item)
    }

    /// The second half: minutes 21 to 40, ending merged.
    fn merged(&self, run: &str, item: i64) {
        self.skip();
        self.state(20, run, RunState::Working, None);
        self.state(25, run, RunState::Verifying, Some(2.5));
        self.gates(25, 26, run, ValidationKind::Verify, &[("test", 1, true)]);
        self.state(26, run, RunState::Succeeded, None);
        self.merge_to(27, item, MergeState::Queued);
        self.merge_to(28, item, MergeState::Reviewing);
        self.review(run, 2, 29, 33, 0.5);
        self.event(
            34,
            "merge.review_approved",
            run,
            json!({ "patch_id": "p", "branch": "feat/x" }),
        );
        self.merge_to(35, item, MergeState::Merging);
        self.merge_to(36, item, MergeState::Merged);
    }
}

fn story_timeline() -> Vec<(String, i64, i64)> {
    [
        ("run", 1, 36),
        ("work", 1, 3),
        ("waiting for owner", 3, 5),
        ("work", 5, 8),
        ("gate fmt", 8, 9),
        ("gate test", 9, 10),
        ("merge", 11, 19),
        ("gate test", 12, 13),
        ("review", 14, 18),
        ("work", 20, 25),
        ("gate test", 25, 26),
        ("merge", 27, 36),
        ("review", 29, 33),
    ]
    .map(|(name, from, to)| (name.to_string(), from, to))
    .to_vec()
}

fn traced(content: bool) -> Repo {
    let r = Repo::initialised();
    telemetry_on(&r, content);
    r.set_config("worker.model", "sonnet");
    r.set_config("review.model", "opus");
    r
}

/// Traces only, as a receiver that takes nothing else.
fn traces_to(receiver: &Receiver) -> (&'static str, String) {
    (
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        format!("{}/v1/traces", receiver.url),
    )
}

fn once_traced(r: &Repo, receiver: &Receiver) -> Output {
    let (name, url) = traces_to(receiver);
    once(r, &[(name, &url)])
}

/// The costs of `spans`, with the minute each span started.
fn costs(spans: &[Value]) -> Vec<(i64, f64)> {
    let mut costs: Vec<(i64, f64)> = spans
        .iter()
        .filter_map(|s| {
            let cost = attributes(s).get("gen_ai.usage.cost")?.parse().unwrap();
            Some((minute_of(s, "startTimeUnixNano"), cost))
        })
        .collect();
    costs.sort_by_key(|(at, _)| *at);
    costs
}

fn ids(spans: &[Value]) -> BTreeMap<(String, i64), String> {
    spans
        .iter()
        .map(|s| {
            let key = (
                s["name"].as_str().unwrap().into(),
                minute_of(s, "startTimeUnixNano"),
            );
            (key, s["spanId"].as_str().unwrap().into())
        })
        .collect()
}

#[test]
fn a_run_that_is_sent_back_and_reviewed_twice_is_one_trace_in_order() {
    let r = traced(false);
    let receiver = Receiver::start(Answer::Accept);
    once_traced(&r, &receiver);
    let story = Story::new(&r, "Sweep the SECRET yard");
    let (run, item) = story.sent_back();
    story.merged(&run, item);
    once_traced(&r, &receiver);

    let spans = spans(&receiver);
    assert_eq!(timeline(&spans), story_timeline(), "{spans:#?}");
    let root = named(&spans, "run")[0];
    for s in &spans {
        assert_eq!(s["traceId"], root["traceId"], "{s}");
        let a = attributes(s);
        let repository = r.path().file_name().unwrap().to_string_lossy();
        assert_eq!(a["session.id"], format!("{repository}/{}", story.task), "{s}");
        assert_eq!(a["klobuk.issue"], story.task.as_str(), "{s}");
        assert_eq!(a["klobuk.run"], run, "{s}");
        assert_eq!(a["klobuk.run.attempt"], "1", "{s}");
        if s["name"] != "run" {
            assert_eq!(s["parentSpanId"], root["spanId"], "{s}");
        }
        assert!(!s.to_string().contains("SECRET"), "{s}");
    }
    assert_eq!(ids(&spans).len(), spans.len());
    let distinct: std::collections::BTreeSet<_> = ids(&spans).into_values().collect();
    assert_eq!(distinct.len(), spans.len(), "{spans:#?}");
    assert_eq!(attributes(root)["klobuk.run.outcome"], "merged");
    let merges = named(&spans, "merge");
    assert_eq!(attributes(merges[0])["klobuk.merge.outcome"], "failed");
    assert_eq!(attributes(merges[1])["klobuk.merge.outcome"], "merged");

    // model and cost: on work and review only
    for s in &spans {
        let a = attributes(s);
        let model = match s["name"].as_str().unwrap() {
            "work" => Some("sonnet"),
            "review" => Some("opus"),
            _ => None,
        };
        assert_eq!(a.get("gen_ai.request.model").map(String::as_str), model, "{s}");
        if model.is_some() {
            assert_eq!(a["langfuse.observation.type"], "generation", "{s}");
        }
    }
    // read in one go, the run has its whole cost already when its first end is read: each dollar once
    assert_eq!(costs(&spans), [(5, 2.5), (14, 0.25), (29, 0.5)]);
}

#[test]
fn a_restart_in_the_middle_of_a_run_keeps_the_trace_and_the_ids() {
    // the same story, told to one loop at once and to two loops in halves
    let r = traced(false);
    let receiver = Receiver::start(Answer::Accept);
    once_traced(&r, &receiver);
    let story = Story::new(&r, "Sweep the yard");
    let (run, item) = story.sent_back();
    once_traced(&r, &receiver);
    let half = spans(&receiver);
    assert!(named(&half, "run").is_empty(), "not finished: {half:#?}");
    assert_eq!(half.len(), 8, "{half:#?}");

    story.merged(&run, item);
    let second = Receiver::start(Answer::Accept);
    once_traced(&r, &second);
    let rest = spans(&second);
    let mut all = half.clone();
    all.extend(rest.clone());
    assert_eq!(timeline(&all), story_timeline(), "{all:#?}");
    // each part of the run's cost on the work it was spent on
    assert_eq!(costs(&all), [(5, 1.0), (14, 0.25), (20, 1.5), (29, 0.5)]);
    assert!(all.iter().all(|s| s["traceId"] == all[0]["traceId"]));

    // a loop that lost its position says the same again, under the same ids
    let db = story.sql();
    let first: i64 = db
        .query_row("SELECT min(seq) FROM events", [], |row| row.get(0))
        .unwrap();
    let ts: String = db
        .query_row("SELECT ts FROM events WHERE seq = ?1", [first], |row| row.get(0))
        .unwrap();
    std::fs::write(
        r.path().join(".factory/runs/otlp-traces.cursor"),
        format!("{first} {ts}\n"),
    )
    .unwrap();
    let again = Receiver::start(Answer::Accept);
    once_traced(&r, &again);
    let repeated = spans(&again);
    assert_eq!(ids(&repeated), ids(&all));
    assert_eq!(costs(&repeated), costs(&all));
}

#[test]
fn a_run_that_ends_badly_has_closed_spans_and_says_how() {
    for (state, lost, outcome) in [
        (RunState::Aborted, false, "aborted"),
        (RunState::Failed, false, "failed"),
        (RunState::Failed, true, "lost"),
    ] {
        let r = traced(false);
        let receiver = Receiver::start(Answer::Accept);
        once_traced(&r, &receiver);
        let story = Story::new(&r, "Sweep the yard");
        let run = story.run_of(1, &story.task);
        story.state(2, &run, RunState::Working, None);
        story.state(3, &run, RunState::Blocked, None);
        story.state(7, &run, state, Some(0.5));
        if lost {
            story.event(7, "run.lost", &run, json!({ "reason": "SECRET REASON" }));
        }
        once_traced(&r, &receiver);

        let spans = spans(&receiver);
        assert_eq!(
            timeline(&spans),
            [("run", 1, 7), ("work", 1, 3), ("waiting for owner", 3, 7)].map(|(n, a, b)| (
                n.to_string(),
                a,
                b
            )),
            "{outcome}: {spans:#?}"
        );
        let root = named(&spans, "run")[0];
        assert_eq!(attributes(root)["klobuk.run.outcome"], outcome);
        assert_eq!(root["status"]["code"], 2, "{root}");
        assert_eq!(attributes(named(&spans, "work")[0])["gen_ai.usage.cost"], "0.5");
        assert!(!format!("{spans:?}").contains("SECRET"), "{spans:?}");
    }
}

#[test]
fn the_text_of_a_trace_goes_out_only_with_include_content_and_filtered() {
    let r = traced(true);
    let receiver = Receiver::start(Answer::Accept);
    let private = r.path().join("private.toml");
    std::fs::write(&private, "watch = [\"zelda\"]\n").unwrap();
    let (name, url) = traces_to(&receiver);
    let env = [
        (name, url.as_str()),
        (common::ENV_PRIVATE_FILE, private.to_str().unwrap()),
    ];
    once(&r, &env);
    let story = Story::new(&r, "Ask Zelda about the yard");
    let run = story.run_of(1, &story.task);
    story.state(2, &run, RunState::Aborted, None);
    once(&r, &env);
    let root = spans(&receiver);
    let a = attributes(named(&root, "run")[0]);
    assert_eq!(a["klobuk.content.title"], "Ask [redacted] about the yard");
    assert!(!format!("{root:?}").to_lowercase().contains("zelda"), "{root:?}");

    std::fs::write(&private, "watch = [").unwrap();
    story.skip();
    let run = story.run_of(3, &story.task);
    story.state(4, &run, RunState::Aborted, None);
    let broken = Receiver::start(Answer::Accept);
    let (name, url) = traces_to(&broken);
    once(
        &r,
        &[
            (name, url.as_str()),
            (common::ENV_PRIVATE_FILE, private.to_str().unwrap()),
        ],
    );
    let spans = spans(&broken);
    assert_eq!(named(&spans, "run").len(), 1, "{spans:?}");
    assert!(!format!("{spans:?}").contains("yard"), "{spans:?}");
}

#[test]
fn a_run_that_a_new_attempt_replaces_is_closed_too() {
    let r = traced(false);
    let receiver = Receiver::start(Answer::Accept);
    once_traced(&r, &receiver);
    let story = Story::new(&r, "Sweep the yard");
    let first = story.run_of(1, &story.task);
    story.state(2, &first, RunState::Working, None);
    story.state(4, &first, RunState::Succeeded, None);
    let second = story.run_of(9, &story.task);
    story.state(10, &second, RunState::Aborted, None);
    once_traced(&r, &receiver);

    let spans = spans(&receiver);
    let roots = named(&spans, "run");
    assert_eq!(roots.len(), 2, "{spans:#?}");
    assert_eq!(attributes(roots[0])["klobuk.run"], first);
    assert_eq!(attributes(roots[0])["klobuk.run.outcome"], "superseded");
    assert_eq!(minute_of(roots[0], "endTimeUnixNano"), 4);
    assert_ne!(roots[0]["traceId"], roots[1]["traceId"]);
    assert_eq!(attributes(roots[1])["klobuk.run.attempt"], "2");
}

#[test]
fn a_wait_for_a_permission_ends_when_the_request_was_settled() {
    let r = traced(false);
    let receiver = Receiver::start(Answer::Accept);
    once_traced(&r, &receiver);
    let story = Story::new(&r, "Sweep the yard");
    let run = story.run_of(1, &story.task);
    story.state(2, &run, RunState::Working, None);
    let ask = |n: i64, command: &str| {
        let input = json!({ "command": command }).to_string();
        let id = story.store.request_permission(&run, "Bash", &input).unwrap().id;
        story.at(n);
        id
    };
    let settled = |n: i64, id: i64| {
        story
            .sql()
            .execute(
                "UPDATE permissions SET settled_at = ?1 WHERE id = ?2",
                rusqlite::params![minute(n), id],
            )
            .unwrap();
        story.at(n);
    };
    // answered by the owner
    let answered = ask(3, "ls");
    story
        .store
        .answer_permission(answered, &PermissionAnswer::Once, "human")
        .unwrap();
    settled(5, answered);
    // the hook gave up: no event says so
    let given_up = ask(6, "make");
    story.store.close_permission(given_up).unwrap();
    settled(8, given_up);
    // one answer for the run also settles the same call asked twice, with one event
    let first = ask(9, "cargo test");
    let twin = ask(10, "cargo test");
    story
        .store
        .answer_permission(first, &PermissionAnswer::ForRun, "human")
        .unwrap();
    settled(12, first);
    settled(12, twin);
    // still open when the run ends
    ask(14, "git log");
    story.state(20, &run, RunState::Aborted, None);
    once_traced(&r, &receiver);

    let spans = spans(&receiver);
    let waits: Vec<_> = timeline(&spans)
        .into_iter()
        .filter(|(name, ..)| name == "waiting for owner")
        .map(|(_, from, to)| (from, to))
        .collect();
    assert_eq!(waits, [(3, 5), (6, 8), (9, 12), (10, 12), (14, 20)], "{spans:#?}");
}

#[test]
fn switching_telemetry_off_and_on_does_not_count_a_cost_twice() {
    let r = traced(false);
    let receiver = Receiver::start(Answer::Accept);
    once_traced(&r, &receiver);
    let story = Story::new(&r, "Sweep the yard");
    let run = story.run_of(1, &story.task);
    story.state(2, &run, RunState::Succeeded, Some(1.0));
    once_traced(&r, &receiver);

    r.set_config("telemetry.enabled", "false");
    once_traced(&r, &receiver);
    r.set_config("telemetry.enabled", "true");
    once_traced(&r, &receiver);

    story.skip();
    story.state(3, &run, RunState::Working, None);
    story.state(4, &run, RunState::Succeeded, Some(2.5));
    let after = Receiver::start(Answer::Accept);
    once_traced(&r, &after);
    assert_eq!(costs(&spans(&after)), [(3, 1.5)]);
}

#[test]
fn a_cost_the_receiver_never_took_is_not_taken_for_sent() {
    let r = traced(false);
    let down = Receiver::start(Answer::Refuse(500));
    once_traced(&r, &down);
    let story = Story::new(&r, "Sweep the yard");
    let run = story.run_of(1, &story.task);
    story.state(2, &run, RunState::Succeeded, Some(1.0));
    once_traced(&r, &down);

    // switched off, what was not sent is given up: its cost is not
    r.set_config("telemetry.enabled", "false");
    once_traced(&r, &down);
    r.set_config("telemetry.enabled", "true");
    let up = Receiver::start(Answer::Accept);
    once_traced(&r, &up);

    story.skip();
    story.state(3, &run, RunState::Working, None);
    story.state(4, &run, RunState::Succeeded, Some(2.5));
    once_traced(&r, &up);
    assert_eq!(costs(&spans(&up)), [(3, 2.5)]);
}
