//! Logs, metrics and traces of the loop over OTLP/HTTP.
//!
//! Everything that talks to the receiver runs on a thread of its own with its own connection to the
//! store: the loop only hands it the gauges of a tick and its messages through a bounded channel, so
//! a receiver that is slow or down never holds up a tick. Stopping waits a few seconds for what is
//! still to be sent; switching telemetry off waits for nothing. The logs keep their position in the
//! store and move it only after the receiver took them, so an event can go out twice and is not lost
//! to a receiver that is down. What a receiver refuses for what it holds is left behind with a
//! warning: it would be refused again, and would hold back everything after it.
//!
//! The address, the protocol and the headers come from the `OTEL_EXPORTER_OTLP_*` variables, which
//! the exporter reads itself. No error of the exporter is shown: it can quote the address, and a
//! response can quote the headers.

mod metrics;
mod records;
pub mod sessions;
mod traces;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use klobuk_core::config::Config;
use klobuk_core::IssueId;
use klobuk_store::SqliteStore;
use opentelemetry_otlp::Protocol;
use serde_json::{Map, Value};

use super::events::EventLog;
use super::Level;

pub use metrics::Gauges;
use traces::Models;

/// The position of each output in the `events` table, and what the counters have already counted.
const LOGS_CURSOR: &str = ".factory/runs/otlp-logs.cursor";
const METRICS_CURSOR: &str = ".factory/runs/otlp-metrics.cursor";
const TRACES_CURSOR: &str = ".factory/runs/otlp-traces.cursor";
/// Which span of a run carries which part of its cost.
const TRACED_COSTS_FILE: &str = ".factory/runs/otlp-traced-costs.json";
const COUNTED_FILE: &str = ".factory/runs/otlp-counted.json";
/// When each kind of data was last taken by the receiver.
const STATUS_FILE: &str = ".factory/runs/telemetry.json";

/// How long stopping waits for the data that is still to be sent.
const STOP_WAIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_secs(1);
/// The wait before a receiver that did not take the logs is asked again.
const RETRY: Duration = Duration::from_secs(10);
/// Messages kept while the receiver does not take them; the oldest go first.
const KEPT_MESSAGES: usize = 1000;

/// Where one kind of data goes: the host and port of its address, `None` when it goes nowhere.
#[derive(Debug, Default, PartialEq)]
pub struct Targets {
    pub logs: Option<String>,
    pub metrics: Option<String>,
    pub traces: Option<String>,
    /// Why a kind with an address is not sent.
    pub problems: Vec<String>,
}

impl Targets {
    /// What the environment asks for. A kind goes out only when a variable names its address: the
    /// default address of the protocol is never used.
    pub fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Targets {
        let mut targets = Targets::default();
        let kinds = [
            ("logs", "LOGS", &mut targets.logs),
            ("metrics", "METRICS", &mut targets.metrics),
            ("traces", "TRACES", &mut targets.traces),
        ];
        for (kind, name, to) in kinds {
            match target(env, name) {
                Ok(host) => *to = host,
                Err(why) => targets.problems.push(format!("{kind} are not sent: {why}")),
            }
        }
        targets
    }
}

pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn target(env: &dyn Fn(&str) -> Option<String>, signal: &str) -> Result<Option<String>, &'static str> {
    Ok(address(env, signal)?.map(|a| host(&a.url)))
}

/// `host:port` of an address, all of it that is ever shown.
fn host(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port_or_known_default() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

/// The address the variables name for one kind.
struct Address {
    url: reqwest::Url,
    /// It is that kind's own variable, so it is used as it is; the general one gets `/v1/<kind>`.
    own: bool,
}

fn address(env: &dyn Fn(&str) -> Option<String>, signal: &str) -> Result<Option<Address>, &'static str> {
    if env("OTEL_SDK_DISABLED").is_some_and(|v| v.trim().eq_ignore_ascii_case("true")) {
        return Ok(None);
    }
    let asked = env(&format!("OTEL_{signal}_EXPORTER"));
    if asked.is_some_and(|v| !v.split(',').any(|e| e.trim().eq_ignore_ascii_case("otlp"))) {
        return Ok(None);
    }
    let own = |what: &str| {
        env(&format!("OTEL_EXPORTER_OTLP_{signal}_{what}"))
            .or_else(|| env(&format!("OTEL_EXPORTER_OTLP_{what}")))
    };
    let Some(address) = own("ENDPOINT") else {
        return Ok(None);
    };
    if own("PROTOCOL").is_some_and(|p| p.trim().eq_ignore_ascii_case("grpc")) {
        return Err("klobuk speaks OTLP over HTTP only, set the protocol to http/protobuf or http/json");
    }
    match reqwest::Url::parse(address.trim()) {
        Ok(url) if url.host_str().is_some() && matches!(url.scheme(), "http" | "https") => {
            Ok(Some(Address {
                url,
                own: env(&format!("OTEL_EXPORTER_OTLP_{signal}_ENDPOINT")).is_some(),
            }))
        }
        _ => Err("its address is not an http or https URL"),
    }
}

/// The encoding a kind is sent in. Set on the exporter: with both encodings built in, its own default
/// is JSON, and the protocol says protobuf.
fn protocol(signal: &str) -> Protocol {
    let asked = process_env(&format!("OTEL_EXPORTER_OTLP_{signal}_PROTOCOL"))
        .or_else(|| process_env("OTEL_EXPORTER_OTLP_PROTOCOL"));
    match asked {
        Some(p) if p.trim().eq_ignore_ascii_case("http/json") => Protocol::HttpJson,
        _ => Protocol::HttpBinary,
    }
}

/// When the receiver last took logs, metrics and traces, as RFC 3339 times.
pub fn last_sent(root: &Path) -> [Option<String>; 3] {
    let status = read_status(&root.join(STATUS_FILE));
    let at = |kind: &str| status.get(kind).and_then(Value::as_str).map(str::to_string);
    [at("logs"), at("metrics"), at("traces")]
}

fn read_status(path: &Path) -> Map<String, Value> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// What happened to the sends of one kind: warns once, and keeps the time of the last success.
struct Outcome {
    kind: &'static str,
    host: String,
    status: Arc<Mutex<PathBuf>>,
    warned: AtomicBool,
    left: AtomicBool,
}

impl Outcome {
    fn new(kind: &'static str, host: &str, status: &Arc<Mutex<PathBuf>>) -> Outcome {
        Outcome {
            kind,
            host: host.to_string(),
            status: status.clone(),
            warned: Default::default(),
            left: Default::default(),
        }
    }

    fn record(&self, ok: bool) {
        if !ok {
            if !self.warned.swap(true, Ordering::Relaxed) {
                super::warn(&format!(
                    "klobuk serve: telemetry: cannot send {} to {}; the loop goes on and keeps trying",
                    self.kind, self.host
                ));
            }
            return;
        }
        // the lock keeps the kinds from overwriting each other's time
        if let Ok(path) = self.status.lock() {
            let mut status = read_status(&path);
            status.insert(self.kind.into(), super::now().into());
            let _ = std::fs::write(&*path, Value::Object(status).to_string());
        }
    }

    /// Once: the receiver refused something that will not be sent again.
    fn left_behind(&self, why: &str) {
        if !self.left.swap(true, Ordering::Relaxed) {
            super::warn(&format!(
                "klobuk serve: telemetry: {} refused {} for good ({why}); what it refused is left behind",
                self.host, self.kind
            ));
        }
    }
}

enum Msg {
    Gauges(Gauges),
    Message(records::Message),
}

/// The channel of the running sender, for [`forward`].
static SINK: Mutex<Option<SyncSender<Msg>>> = Mutex::new(None);

/// Hands a message of the loop to the sender, when there is one. Never waits.
pub(crate) fn forward(level: Level, issue: Option<&IssueId>, run: Option<&str>, text: &str) {
    let Ok(sink) = SINK.lock() else { return };
    if let Some(tx) = sink.as_ref() {
        let _ = tx.try_send(Msg::Message(records::Message::new(level, issue, run, text)));
    }
}

struct Running {
    tx: SyncSender<Msg>,
    done: Receiver<()>,
    include_content: Arc<AtomicBool>,
    /// The models of the config in force, which the spans of the sessions name.
    models: Arc<Mutex<Models>>,
    /// Set when telemetry is switched off: the sender sends nothing more and ends.
    abandoned: Arc<AtomicBool>,
}

/// The telemetry of one loop, as the config of the current tick asks for it.
pub struct Telemetry {
    root: PathBuf,
    /// `Some(None)`: switched on with nothing to send.
    on: Option<Option<Running>>,
}

impl Telemetry {
    pub fn new(root: &Path) -> Telemetry {
        Telemetry {
            root: root.to_path_buf(),
            on: None,
        }
    }

    /// Starts or stops the sender as `[telemetry]` says.
    pub fn follow(&mut self, config: &Config) {
        let cfg = &config.telemetry;
        if !cfg.enabled {
            self.abandon();
            // what happens while telemetry is off is not sent when it is switched on again. COUNTED_FILE
            // and TRACED_COSTS_FILE stay: a run that ends again adds only the cost that is new to them
            for file in [LOGS_CURSOR, METRICS_CURSOR, TRACES_CURSOR] {
                let _ = std::fs::remove_file(self.root.join(file));
            }
            return;
        }
        let models = Models {
            worker: config.worker.model.clone(),
            reviewer: config.review.model.clone(),
        };
        let running = self
            .on
            .get_or_insert_with(|| start(&self.root, cfg.include_content, models.clone()));
        if let Some(running) = running {
            running
                .include_content
                .store(cfg.include_content, Ordering::Relaxed);
            if let Ok(mut held) = running.models.lock() {
                *held = models;
            }
        }
    }

    pub fn is_sending(&self) -> bool {
        matches!(self.on, Some(Some(_)))
    }

    pub fn gauges(&self, gauges: Gauges) {
        if let Some(Some(running)) = &self.on {
            let _ = running.tx.try_send(Msg::Gauges(gauges));
        }
    }

    /// Takes the sender, so that nothing more is handed to it.
    fn take(&mut self) -> Option<Running> {
        let running = self.on.take()??;
        if let Ok(mut sink) = SINK.lock() {
            *sink = None;
        }
        Some(running)
    }

    /// Ends the sender without waiting for it: a receiver that hangs must not hold up a tick.
    fn abandon(&mut self) {
        if let Some(running) = self.take() {
            running.abandoned.store(true, Ordering::Relaxed);
        }
    }

    /// Sends what is left, waiting [`STOP_WAIT`] at most.
    pub fn stop(&mut self) {
        let Some(running) = self.take() else {
            return;
        };
        let Running { tx, done, .. } = running;
        // the sender ends once it has read everything that is in the channel
        drop(tx);
        let _ = done.recv_timeout(STOP_WAIT);
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        self.stop();
    }
}

fn start(root: &Path, include_content: bool, models: Models) -> Option<Running> {
    let targets = Targets::from_env(&process_env);
    for problem in &targets.problems {
        super::warn(&format!("klobuk serve: telemetry: {problem}"));
    }
    if targets.logs.is_none() && targets.metrics.is_none() && targets.traces.is_none() {
        return None;
    }
    let store = match SqliteStore::open(&root.join(".factory/factory.db")) {
        Ok(store) => store,
        Err(e) => {
            super::warn(&format!("klobuk serve: telemetry: cannot read the store: {e}"));
            return None;
        }
    };
    // the positions are taken now, before the tick: its events are new to them
    let logs = targets.logs.as_ref().map(|host| {
        let log = EventLog::open_at(&store, root.join(LOGS_CURSOR), true);
        (log, host.clone())
    });
    let metrics = targets.metrics.as_ref().map(|host| {
        let log = EventLog::open_at(&store, root.join(METRICS_CURSOR), true);
        (log, host.clone())
    });
    let traces = targets.traces.as_ref().map(|host| {
        let log = EventLog::open_at(&store, root.join(TRACES_CURSOR), true);
        (log, host.clone())
    });
    let models = Arc::new(Mutex::new(models));
    let include_content = Arc::new(AtomicBool::new(include_content));
    let abandoned = Arc::new(AtomicBool::new(false));
    // one slot for every message that is kept, and the gauges of many ticks
    let (tx, rx) = sync_channel(KEPT_MESSAGES);
    let (finished, done) = sync_channel(1);
    let root = root.to_path_buf();
    let (content, off) = (include_content.clone(), abandoned.clone());
    let named = models.clone();
    let spawned = std::thread::Builder::new()
        .name("telemetry".into())
        .spawn(move || {
            let outputs = Outputs {
                logs,
                metrics,
                traces,
            };
            let settings = Settings {
                include_content: &content,
                models: &named,
            };
            send(&root, &store, outputs, &settings, &off, &rx);
            let _ = finished.send(());
        });
    if let Err(e) = spawned {
        super::warn(&format!("klobuk serve: telemetry: cannot start: {e}"));
        return None;
    }
    if let Ok(mut sink) = SINK.lock() {
        *sink = Some(tx.clone());
    }
    Some(Running {
        tx,
        done,
        include_content,
        models,
        abandoned,
    })
}

/// The position and the receiver of each kind that goes out.
struct Outputs {
    logs: Option<(EventLog, String)>,
    metrics: Option<(EventLog, String)>,
    traces: Option<(EventLog, String)>,
}

/// What the loop may change while the sender runs.
struct Settings<'a> {
    include_content: &'a AtomicBool,
    models: &'a Mutex<Models>,
}

/// The work of the sender's thread, until the loop drops its end of the channel.
fn send(
    root: &Path,
    store: &SqliteStore,
    outputs: Outputs,
    settings: &Settings,
    abandoned: &Arc<AtomicBool>,
    rx: &Receiver<Msg>,
) {
    let Outputs {
        logs,
        metrics,
        traces,
    } = outputs;
    let status = Arc::new(Mutex::new(root.join(STATUS_FILE)));
    let resource = records::resource(root);
    let mut metrics = metrics.and_then(|(follower, host)| {
        let outcome = Outcome::new("metrics", &host, &status);
        let counted = root.join(COUNTED_FILE);
        match metrics::Meters::new(resource.clone(), outcome, counted, abandoned.clone()) {
            Ok(meters) => Some((follower, meters)),
            Err(()) => {
                super::warn("klobuk serve: telemetry: cannot set up the export of metrics");
                None
            }
        }
    });
    let mut logs = logs.and_then(|(follower, host)| {
        let outcome = Outcome::new("logs", &host, &status);
        match records::Sender::new(&resource, outcome, abandoned.clone()) {
            Ok(sender) => Some((follower, sender)),
            Err(()) => {
                super::warn("klobuk serve: telemetry: cannot set up the export of logs");
                None
            }
        }
    });
    let mut traces = traces.and_then(|(follower, host)| {
        let outcome = Outcome::new("traces", &host, &status);
        let costs = root.join(TRACED_COSTS_FILE);
        let repository = records::repository(root);
        match traces::Sender::new(&resource, outcome, costs, repository, abandoned.clone()) {
            Ok(sender) => Some((follower, sender)),
            Err(()) => {
                super::warn("klobuk serve: telemetry: cannot set up the export of traces");
                None
            }
        }
    });
    let mut messages = VecDeque::new();
    let mut next = Instant::now();
    loop {
        let stopping = match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(Msg::Gauges(gauges)) => {
                if let Some((_, meters)) = &metrics {
                    meters.gauges(&gauges);
                }
                false
            }
            Ok(Msg::Message(message)) => {
                if logs.is_some() {
                    if messages.len() == KEPT_MESSAGES {
                        messages.pop_front();
                    }
                    messages.push_back(message);
                }
                false
            }
            Err(RecvTimeoutError::Timeout) => false,
            Err(RecvTimeoutError::Disconnected) => true,
        };
        // switched off: the meters are dropped, and their exporter sends nothing any more
        if abandoned.load(Ordering::Relaxed) {
            return;
        }
        if !stopping && Instant::now() < next {
            continue;
        }
        next = Instant::now() + POLL;
        if let Some((follower, meters)) = &mut metrics {
            follower.drain_pages(store, &mut |events| {
                meters.count(store, events);
                true
            });
        }
        // before the logs: a receiver of logs that hangs must not take the metrics with it
        if stopping {
            if let Some((_, meters)) = metrics.take() {
                meters.shutdown();
            }
        }
        let content = settings.include_content.load(Ordering::Relaxed);
        // traces before logs, like the metrics: stopping waits a few seconds for all of them
        if let Some((follower, sender)) = &mut traces {
            let filter = records::Filter::load(content);
            let models = settings.models.lock().map(|m| m.clone()).unwrap_or_default();
            if !follower.drain_pages(store, &mut |events| {
                sender.events(store, events, &models, filter.as_ref())
            }) {
                next = Instant::now() + RETRY;
            }
        }
        if let Some((follower, sender)) = &mut logs {
            let filter = records::Filter::load(content);
            let sent = follower.drain_pages(store, &mut |events| sender.events(events, filter.as_ref()))
                && (messages.is_empty() || sender.messages(messages.make_contiguous(), filter.as_ref()));
            if sent {
                messages.clear();
            } else {
                next = Instant::now() + RETRY;
            }
        }
        if stopping {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets(vars: &[(&str, &str)]) -> Targets {
        Targets::from_env(&|name| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string()))
    }

    #[test]
    fn switching_off_does_not_wait_for_the_sender() {
        // a sender that is held by its receiver: it never says it is done
        let (tx, _rx) = sync_channel(1);
        let (_finished, done) = sync_channel(1);
        let dir = tempfile::tempdir().unwrap();
        let mut telemetry = Telemetry::new(dir.path());
        telemetry.on = Some(Some(Running {
            tx,
            done,
            include_content: Arc::default(),
            models: Arc::default(),
            abandoned: Arc::default(),
        }));

        let started = Instant::now();
        telemetry.follow(&Config::default());
        assert!(started.elapsed() < STOP_WAIT, "{:?}", started.elapsed());
        assert!(!telemetry.is_sending());
    }

    #[test]
    fn a_kind_needs_an_address_of_its_own_or_the_general_one() {
        assert_eq!(targets(&[]), Targets::default());
        let traces = targets(&[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://a:1/v1/traces")]);
        assert_eq!(
            (traces.logs, traces.metrics, traces.traces.as_deref()),
            (None, None, Some("a:1"))
        );
        let both = targets(&[(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "http://user:key@a:4318/x?token=key",
        )]);
        assert_eq!(both.logs.as_deref(), Some("a:4318"));
        assert_eq!(both.metrics.as_deref(), Some("a:4318"));
        assert_eq!(both.traces.as_deref(), Some("a:4318"));
        let one = targets(&[("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "https://b/v1/logs")]);
        assert_eq!((one.logs.as_deref(), one.metrics), (Some("b:443"), None));
    }

    #[test]
    fn exporters_and_the_sdk_can_be_switched_off() {
        let address = ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://a:4318");
        let no_logs = targets(&[address, ("OTEL_LOGS_EXPORTER", "none")]);
        assert_eq!((no_logs.logs, no_logs.metrics.is_some()), (None, true));
        let no_metrics = targets(&[address, ("OTEL_METRICS_EXPORTER", "None")]);
        assert_eq!((no_metrics.logs.is_some(), no_metrics.metrics), (true, None));
        let no_traces = targets(&[address, ("OTEL_TRACES_EXPORTER", "none")]);
        assert_eq!((no_traces.logs.is_some(), no_traces.traces), (true, None));
        assert_eq!(
            targets(&[address, ("OTEL_SDK_DISABLED", "TRUE")]),
            Targets::default()
        );
    }

    #[test]
    fn grpc_and_a_broken_address_are_said_without_the_address() {
        let grpc = targets(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://a:4317"),
            ("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc"),
        ]);
        assert_eq!((grpc.logs.as_deref(), grpc.problems.len()), (None, 3));
        let broken = targets(&[("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "secret-key")]);
        assert_eq!(broken.problems.len(), 1);
        assert!(!broken.problems[0].contains("secret"), "{broken:?}");
    }
}
