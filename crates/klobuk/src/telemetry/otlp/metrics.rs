//! The metrics of the loop. They carry the current time, and no issue number: every new value of a
//! label is a new series at the receiver.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use klobuk_core::brief::parse_verdict;
use klobuk_core::brief::Verdict;
use klobuk_core::{CommentType, Event, IssueId, IssueStore, IssueType, RunState};
use klobuk_store::SqliteStore;
use opentelemetry::metrics::{Counter, Gauge, Histogram, MeterProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_otlp::{MetricExporter, WithExportConfig as _};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{SdkMeterProvider, Temporality};
use opentelemetry_sdk::Resource;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::Outcome;

/// What the store shows after a tick.
#[derive(Debug, Default)]
pub struct Gauges {
    pub workers_active: u64,
    pub queue_size: u64,
    pub waiting_for_owner: u64,
    /// The used percentage of each usage window that has a reading.
    pub limits: Vec<(&'static str, f64)>,
}

/// The exporter of the SDK, with its failures said once and its successes noted.
struct Watched {
    inner: MetricExporter,
    outcome: Arc<Outcome>,
    abandoned: Arc<AtomicBool>,
}

impl PushMetricExporter for Watched {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        // switched off: nothing leaves, also not the last export of a provider that is dropped
        if self.abandoned.load(Ordering::Relaxed) {
            return Ok(());
        }
        let result = self.inner.export(metrics).await;
        self.outcome.record(result.is_ok());
        result
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn temporality(&self) -> Temporality {
        self.inner.temporality()
    }
}

pub(super) struct Meters {
    provider: SdkMeterProvider,
    cost: Counter<f64>,
    run_duration: Histogram<f64>,
    gate_duration: Histogram<f64>,
    verdicts: Counter<u64>,
    workers: Gauge<u64>,
    queue: Gauge<u64>,
    waiting: Gauge<u64>,
    limit: Gauge<f64>,
    /// The runs that have been counted, each with the cost the counter holds of it: a run that is sent
    /// back ends again. Its cost grows, and its duration is that of its first end, since a histogram
    /// cannot take an observation back.
    // shortcut: one entry per run, never pruned; prune when the file is rewritten slowly (>10k runs)
    counted: BTreeMap<String, f64>,
    counted_file: PathBuf,
}

impl Meters {
    pub(super) fn new(
        resource: Resource,
        outcome: Outcome,
        counted_file: PathBuf,
        abandoned: Arc<AtomicBool>,
    ) -> Result<Meters, ()> {
        let inner = MetricExporter::builder()
            .with_http()
            .with_protocol(super::protocol("METRICS"))
            .build()
            .map_err(drop)?;
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(Watched {
                inner,
                outcome: Arc::new(outcome),
                abandoned,
            })
            .with_resource(resource)
            .build();
        let meter = provider.meter("klobuk");
        let counted = std::fs::read(&counted_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Ok(Meters {
            cost: meter.f64_counter("klobuk.run.cost").with_unit("USD").build(),
            run_duration: meter
                .f64_histogram("klobuk.run.duration")
                .with_unit("s")
                .with_boundaries(vec![
                    60.0, 300.0, 600.0, 1200.0, 1800.0, 3600.0, 5400.0, 7200.0, 14400.0,
                ])
                .build(),
            gate_duration: meter
                .f64_histogram("klobuk.gate.duration")
                .with_unit("s")
                .with_boundaries(vec![
                    1.0, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 3600.0, 7200.0,
                ])
                .build(),
            verdicts: meter.u64_counter("klobuk.review.verdicts").build(),
            workers: meter.u64_gauge("klobuk.workers.active").build(),
            queue: meter.u64_gauge("klobuk.queue.size").build(),
            waiting: meter.u64_gauge("klobuk.waiting_for_owner").build(),
            limit: meter.f64_gauge("klobuk.limit.used").with_unit("%").build(),
            counted,
            counted_file,
            provider,
        })
    }

    pub(super) fn gauges(&self, g: &super::Gauges) {
        self.workers.record(g.workers_active, &[]);
        self.queue.record(g.queue_size, &[]);
        self.waiting.record(g.waiting_for_owner, &[]);
        for (window, used) in &g.limits {
            self.limit.record(*used, &[KeyValue::new("window", *window)]);
        }
    }

    /// Adds what `events` say happened. What cannot be looked up is left out.
    pub(super) fn count(&mut self, store: &SqliteStore, events: &[Event]) {
        for e in events {
            let text = |name: &str| e.payload.get(name).and_then(|v| v.as_str());
            match e.kind.as_str() {
                "run.state" if text("to").is_some_and(ended) => self.run_ended(store, e),
                "validation.recorded" => self.gates(store, e),
                "comment.added" if text("type") == Some(CommentType::Decision.as_str()) => {
                    self.verdict(store, e)
                }
                _ => {}
            }
        }
    }

    fn run_ended(&mut self, store: &SqliteStore, e: &Event) {
        let Some(Ok(Some(run))) = e.run_id.as_deref().map(|id| store.get_run(id)) else {
            return;
        };
        let labels = [
            KeyValue::new("role", role(store, &run.issue_id)),
            KeyValue::new("result", e.payload["to"].as_str().unwrap_or_default().to_string()),
        ];
        let counted = self.counted.get(&run.id).copied();
        let before = counted.unwrap_or_default();
        if run.cost_usd > before {
            self.cost.add(run.cost_usd - before, &labels);
        }
        if counted.is_none() || run.cost_usd > before {
            self.counted.insert(run.id.clone(), run.cost_usd.max(before));
            if let Ok(text) = serde_json::to_vec(&self.counted) {
                let _ = std::fs::write(&self.counted_file, text);
            }
        }
        if counted.is_some() {
            return;
        }
        let time = |t: &str| OffsetDateTime::parse(t, &Rfc3339).ok();
        let finished = run.finished_at.as_deref().unwrap_or(&e.ts);
        if let (Some(start), Some(end)) = (time(&run.started_at), time(finished)) {
            self.run_duration
                .record((end - start).as_seconds_f64().max(0.0), &labels);
        }
    }

    fn gates(&self, store: &SqliteStore, e: &Event) {
        let (Some(issue), Some(id)) = (&e.issue_id, e.payload["id"].as_i64()) else {
            return;
        };
        let Ok(all) = store.validations(Some(issue)) else {
            return;
        };
        let Some(validation) = all.iter().find(|v| v.id == id) else {
            return;
        };
        for gate in &validation.gates {
            // neither attempts nor time: the gate did not run
            if gate.attempts == 0 && gate.duration_ms == 0 {
                continue;
            }
            self.gate_duration.record(
                gate.duration_ms as f64 / 1000.0,
                &[
                    KeyValue::new("gate", gate.name.clone()),
                    KeyValue::new("stage", validation.kind.as_str()),
                    KeyValue::new("result", if gate.ok { "pass" } else { "fail" }),
                ],
            );
        }
    }

    /// A verdict is a DECISION of a review issue's lane whose first line reads as one.
    fn verdict(&self, store: &SqliteStore, e: &Event) {
        let (Some(issue), Some(id)) = (&e.issue_id, e.payload["comment_id"].as_i64()) else {
            return;
        };
        let Ok(comments) = store.comments(issue) else {
            return;
        };
        let Some(comment) = comments.iter().find(|c| c.id == id) else {
            return;
        };
        let author = comment.author.strip_prefix("agent:").unwrap_or(&comment.author);
        let Ok(author) = author.parse::<IssueId>() else {
            return;
        };
        if role(store, &author) != "reviewer" {
            return;
        }
        let verdict = match parse_verdict(&comment.body) {
            Some(Verdict::Approve) => "approve",
            Some(Verdict::Changes(_)) => "changes",
            None => return,
        };
        self.verdicts.add(1, &[KeyValue::new("verdict", verdict)]);
    }

    pub(super) fn shutdown(self) {
        let _ = self.provider.shutdown();
    }
}

fn ended(state: &str) -> bool {
    state.parse::<RunState>().is_ok_and(|s| s.is_terminal())
}

fn role(store: &SqliteStore, issue: &IssueId) -> &'static str {
    match store.get_issue(issue) {
        Ok(Some(i)) if i.kind == IssueType::Review => "reviewer",
        _ => "worker",
    }
}
