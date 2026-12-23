//! The trace of a worker run, built from the stored events once what a span stands for is over.
//!
//! Nothing of a span is kept in memory: it is built from the whole history of the run when the event
//! that ends it goes by, and its ids come from the run and from the event that began it. A loop that
//! was restarted, or that says something again, therefore says it under the same ids.
//!
//! A span goes out once it has ended. The work of the worker and its waits go out when the run does
//! (`succeeded`, `failed`, `aborted`), when its cost is known; a gate, a review and a turn in the
//! merge queue when each is over; and the root when the run is merged, skipped, failed or aborted, or
//! when a new attempt replaces it. A run that is still going has no root.
//!
//! The store keeps the cost of a run as it is now, not as it was at each end. A loop that reads two
//! ends of a run at once therefore puts its whole cost on the work before the first.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use futures_executor::block_on;
use klobuk_core::run::{PERMISSION_ASKED, RUN_LOST};
use klobuk_core::{Event, IssueId, IssueStore, IssueType, Run, RunState, StoreError};
use klobuk_store::SqliteStore;
use opentelemetry::trace::{SpanContext, SpanId, SpanKind, Status, TraceFlags, TraceId, TraceState};
use opentelemetry::{InstrumentationScope, KeyValue};
use opentelemetry_otlp::{SpanExporter, WithExportConfig as _};
use opentelemetry_sdk::trace::{SpanData, SpanExporter as _};
use opentelemetry_sdk::Resource;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::records::{refused_for_good, Filter};
use super::Outcome;

/// The model each kind of session is started with.
#[derive(Clone, Debug, Default)]
pub(super) struct Models {
    /// `None`: Claude Code picks it, and klobuk does not know which.
    pub(super) worker: Option<String>,
    pub(super) reviewer: String,
}

/// The cost each span of a run carries, by run and span id: a run that is sent back has several
/// spans of work, and its cost only grows.
// shortcut: one entry per run, never pruned; prune when the file is rewritten slowly (>10k runs)
type Costs = BTreeMap<String, BTreeMap<String, f64>>;

pub(super) struct Sender {
    exporter: SpanExporter,
    outcome: Outcome,
    abandoned: Arc<AtomicBool>,
    costs_file: PathBuf,
    costs: Costs,
    /// Tells the sessions of one repository from those of another with the same issue prefix.
    repository: String,
}

impl Sender {
    pub(super) fn new(
        resource: &Resource,
        outcome: Outcome,
        costs_file: PathBuf,
        repository: String,
        abandoned: Arc<AtomicBool>,
    ) -> Result<Sender, ()> {
        let mut exporter = SpanExporter::builder()
            .with_http()
            .with_protocol(super::protocol("TRACES"))
            .build()
            .map_err(drop)?;
        exporter.set_resource(resource);
        let costs = std::fs::read(&costs_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Ok(Sender {
            exporter,
            outcome,
            abandoned,
            costs_file,
            costs,
            repository,
        })
    }

    /// Sends the spans that `page` brought to an end. `false`: the page stays new.
    pub(super) fn events(
        &mut self,
        store: &SqliteStore,
        page: &[Event],
        models: &Models,
        filter: Option<&Filter>,
    ) -> bool {
        if !page.iter().any(ends_something) {
            return true;
        }
        // shortcut: the whole log is read for a page that ends a span; keep it by run past 100k events
        let Ok(history) = history(store) else {
            return false;
        };
        // kept only once the receiver took the spans: a cost that never arrived is not one that was sent,
        // and a page that is sent again is built again under the same ids
        let mut costs = self.costs.clone();
        let mut build = Build {
            store,
            history: &history,
            models,
            filter,
            costs: &mut costs,
            repository: &self.repository,
            spans: Vec::new(),
        };
        for e in page.iter().filter(|e| ends_something(e)) {
            if build.ended(e).is_err() {
                return false;
            }
        }
        let spans = build.spans;
        if !self.export(&spans) {
            return false;
        }
        if costs != self.costs {
            if let Ok(text) = serde_json::to_vec(&costs) {
                let _ = std::fs::write(&self.costs_file, text);
            }
            self.costs = costs;
        }
        true
    }

    /// Whether these spans are done with, as for the log records.
    fn export(&self, spans: &[SpanData]) -> bool {
        if spans.is_empty() {
            return true;
        }
        if self.abandoned.load(Ordering::Relaxed) {
            return false;
        }
        let Err(error) = block_on(self.exporter.export(spans.to_vec())) else {
            self.outcome.record(true);
            return true;
        };
        let Some(why) = refused_for_good(&error.to_string()) else {
            self.outcome.record(false);
            return false;
        };
        if spans.len() > 1 {
            let (first, rest) = spans.split_at(spans.len() / 2);
            return self.export(first) && self.export(rest);
        }
        self.outcome.left_behind(why);
        true
    }
}

fn to(e: &Event) -> Option<&str> {
    e.payload.get("to").and_then(|v| v.as_str())
}

fn run_ends(e: &Event) -> bool {
    e.kind == "run.state" && to(e).is_some_and(|s| s.parse::<RunState>().is_ok_and(|s| s.is_terminal()))
}

fn leaves_the_queue(e: &Event) -> bool {
    e.kind == "merge.state" && matches!(to(e), Some("merged" | "failed" | "blocked" | "skipped"))
}

fn ends_something(e: &Event) -> bool {
    match e.kind.as_str() {
        // only a later attempt can end an earlier one
        "run.created" => e.payload["attempt"].as_i64() > Some(1),
        RUN_LOST | "validation.recorded" => true,
        _ => run_ends(e) || leaves_the_queue(e),
    }
}

fn history(store: &SqliteStore) -> Result<Vec<Event>, StoreError> {
    let mut all: Vec<Event> = Vec::new();
    loop {
        let page = store.events_since(all.last().map_or(0, |e| e.seq), 1000)?;
        if page.is_empty() {
            return Ok(all);
        }
        all.extend(page);
    }
}

fn at(time: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(time, &Rfc3339).ok()
}

/// FNV-1a: ids must be the same in every release, which the hashes of the standard library are not.
fn fnv(text: &str) -> u128 {
    text.bytes()
        .fold(0x6c62_272e_07bb_0142_62b8_2175_6295_c58d, |hash, byte| {
            (hash ^ u128::from(byte)).wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b)
        })
}

fn span_id(run: &str, what: &str) -> SpanId {
    SpanId::from_bytes((fnv(&format!("{run}/{what}")) as u64).to_be_bytes())
}

/// The part of a state of a run that a span stands for.
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Work,
    Wait,
    /// Verification, which the gates have spans for, and the time after the end.
    Other,
}

fn phase(state: &str) -> Phase {
    match state {
        "starting" | "working" | "finishing" => Phase::Work,
        "blocked" | "stalled" | "over_budget" => Phase::Wait,
        _ => Phase::Other,
    }
}

struct Build<'a> {
    store: &'a SqliteStore,
    history: &'a [Event],
    models: &'a Models,
    filter: Option<&'a Filter>,
    costs: &'a mut Costs,
    repository: &'a str,
    spans: Vec<SpanData>,
}

impl<'a> Build<'a> {
    /// Adds the spans that `e` ended. What cannot be looked up is left out.
    fn ended(&mut self, e: &'a Event) -> Result<(), StoreError> {
        let Some(run) = e.run_id.as_deref().map(|id| self.store.get_run(id)) else {
            return Ok(());
        };
        let Some(run) = run? else {
            return Ok(());
        };
        let Some(issue) = self.store.get_issue(&run.issue_id)? else {
            return Ok(());
        };
        if issue.kind == IssueType::Review {
            // the reviewer's run is a part of the trace of the run it reviews
            if run_ends(e) {
                if let Some(parent) = &issue.parent_id {
                    self.review(e, &run, parent)?;
                }
            }
            return Ok(());
        }
        match e.kind.as_str() {
            "run.state" => {
                self.sitting(e, &run)?;
                if matches!(to(e), Some("failed" | "aborted")) {
                    self.root(e, &run)?;
                }
            }
            "validation.recorded" => self.gates(e, &run)?,
            "run.created" => self.superseded(e, &run)?,
            "merge.state" => {
                self.queue_turn(e, &run);
                if matches!(to(e), Some("merged" | "skipped")) {
                    self.root(e, &run)?;
                }
            }
            _ if run.state == RunState::Failed => self.root(e, &run)?,
            _ => {}
        }
        Ok(())
    }

    fn of_run(&self, run: &'a str) -> impl DoubleEndedIterator<Item = &'a Event> + use<'a, '_> {
        let history: &'a [Event] = self.history;
        history.iter().filter(move |e| e.run_id.as_deref() == Some(run))
    }

    /// One span of the trace of `run`; `what` tells it from the others of the run.
    fn span(
        &self,
        run: &Run,
        what: &str,
        name: impl Into<std::borrow::Cow<'static, str>>,
        from: &str,
        until: &str,
    ) -> Option<SpanData> {
        let (from, until) = (at(from)?, at(until)?);
        let id = span_id(&run.id, what);
        let issue = run.issue_id.as_str().to_string();
        Some(SpanData {
            span_context: SpanContext::new(
                TraceId::from_bytes(fnv(&run.id).to_be_bytes()),
                id,
                TraceFlags::SAMPLED,
                false,
                TraceState::default(),
            ),
            parent_span_id: if what == "run" {
                SpanId::INVALID
            } else {
                span_id(&run.id, "run")
            },
            parent_span_is_remote: false,
            span_kind: SpanKind::Internal,
            name: name.into(),
            start_time: SystemTime::from(from),
            end_time: SystemTime::from(until.max(from)),
            attributes: vec![
                KeyValue::new("session.id", format!("{}/{issue}", self.repository)),
                KeyValue::new("langfuse.trace.name", format!("{issue} run {}", run.attempt)),
                KeyValue::new("klobuk.issue", issue),
                KeyValue::new("klobuk.run", run.id.clone()),
                KeyValue::new("klobuk.run.attempt", run.attempt),
            ],
            dropped_attributes_count: 0,
            events: Default::default(),
            links: Default::default(),
            status: Status::Unset,
            instrumentation_scope: InstrumentationScope::builder("klobuk").build(),
        })
    }

    /// The same span built twice by one page goes out once, as it was built last.
    fn add(&mut self, span: SpanData) {
        let id = span.span_context.span_id();
        self.spans.retain(|s| s.span_context.span_id() != id);
        self.spans.push(span);
    }

    /// The work and the waits of `run` since it last ended, up to `end`, which ends it again.
    fn sitting(&mut self, end: &Event, run: &Run) -> Result<(), StoreError> {
        let events: Vec<&Event> = self.of_run(&run.id).filter(|e| e.seq <= end.seq).collect();
        let began = events
            .iter()
            .rposition(|e| e.seq < end.seq && run_ends(e))
            .map_or(0, |i| i + 1);
        let mut open: Option<(Phase, &Event)> = None;
        let mut over: Vec<(Phase, &Event, &str)> = Vec::new();
        for e in &events[began..] {
            let next = match e.kind.as_str() {
                "run.created" => Phase::Work,
                "run.state" => to(e).map_or(Phase::Other, phase),
                _ => continue,
            };
            if open.is_some_and(|(now, _)| now == next) {
                continue;
            }
            if let Some((phase, from)) = open.take() {
                over.push((phase, from, &e.ts));
            }
            open = (next != Phase::Other).then_some((next, e));
        }
        let mut work = Vec::new();
        for (phase, from, until) in over {
            let kind = if phase == Phase::Work {
                "work"
            } else {
                "waiting for owner"
            };
            let what = format!("{kind}/{}", from.seq);
            let Some(mut span) = self.span(run, &what, kind, &from.ts, until) else {
                continue;
            };
            if phase == Phase::Work {
                generation(&mut span, self.models.worker.as_deref());
                work.push(span);
            } else {
                let state = to(from).unwrap_or_default().to_string();
                span.attributes.push(KeyValue::new("klobuk.wait", state));
                self.add(span);
            }
        }
        for asked in events[began..].iter().filter(|e| e.kind == PERMISSION_ASKED) {
            if asked.payload["state"] != "pending" {
                continue;
            }
            // most ways a request is settled write no event: the store keeps the time of each
            let request = match asked.payload["id"].as_i64() {
                Some(id) => self.store.permission(id)?,
                None => None,
            };
            // one that nothing settled is closed by the store as the run ends
            let until = request
                .and_then(|r| r.settled_at)
                .filter(|settled| at(settled) < at(&end.ts))
                .unwrap_or_else(|| end.ts.clone());
            let what = format!("permission/{}", asked.seq);
            if let Some(mut span) = self.span(run, &what, "waiting for owner", &asked.ts, &until) {
                span.attributes.push(KeyValue::new("klobuk.wait", "permission"));
                self.add(span);
            }
        }
        // what the run has cost and no other span carries goes on the last work of this sitting
        if let Some(last) = work.last_mut() {
            let id = last.span_context.span_id().to_string();
            let carried = self.costs.entry(run.id.clone()).or_default();
            let others: f64 = carried.iter().filter(|(k, _)| **k != id).map(|(_, v)| v).sum();
            let cost = *carried.entry(id).or_insert((run.cost_usd - others).max(0.0));
            if cost > 0.0 {
                last.attributes.push(KeyValue::new("gen_ai.usage.cost", cost));
            }
        }
        for span in work {
            self.add(span);
        }
        Ok(())
    }

    /// The reviewer run `reviewer` that `end` ended, in the trace of the run of `task` it judged.
    fn review(&mut self, end: &Event, reviewer: &Run, task: &IssueId) -> Result<(), StoreError> {
        let Some(created) = self.of_run(&reviewer.id).find(|e| e.kind == "run.created") else {
            return Ok(());
        };
        let asked = self.history.iter().rfind(|e| {
            e.seq < created.seq && e.issue_id.as_ref() == Some(task) && e.kind == "merge.review_started"
        });
        let Some(asked) = asked else {
            return Ok(());
        };
        let Some(run) = asked.run_id.as_deref().map(|id| self.store.get_run(id)) else {
            return Ok(());
        };
        let Some(run) = run? else {
            return Ok(());
        };
        let what = format!("review/{}", reviewer.id);
        let Some(mut span) = self.span(&run, &what, "review", &created.ts, &end.ts) else {
            return Ok(());
        };
        generation(&mut span, Some(&self.models.reviewer));
        if let Some(round) = asked.payload["round"].as_i64() {
            span.attributes.push(KeyValue::new("klobuk.review.round", round));
        }
        if reviewer.cost_usd > 0.0 {
            span.attributes
                .push(KeyValue::new("gen_ai.usage.cost", reviewer.cost_usd));
        }
        if to(end) != Some("succeeded") {
            span.status = Status::error(to(end).unwrap_or_default().to_string());
        }
        self.add(span);
        Ok(())
    }

    /// A span for each gate of the validation that `e` recorded: they ran one after another.
    fn gates(&mut self, e: &Event, run: &Run) -> Result<(), StoreError> {
        let id = e.payload["id"].as_i64();
        let all = self.store.validations(Some(&run.issue_id))?;
        let Some(validation) = all.iter().find(|v| Some(v.id) == id) else {
            return Ok(());
        };
        let (Some(mut from), Some(finished)) = (at(&validation.started_at), at(&validation.finished_at))
        else {
            return Ok(());
        };
        let text = |t: OffsetDateTime| t.format(&Rfc3339).unwrap_or_default();
        for (index, gate) in validation.gates.iter().enumerate() {
            // neither attempts nor time: the gate did not run
            if gate.attempts == 0 && gate.duration_ms == 0 {
                continue;
            }
            let took = time::Duration::milliseconds(i64::try_from(gate.duration_ms).unwrap_or(i64::MAX));
            let until = from.saturating_add(took).min(finished.max(from));
            let what = format!("gate/{}/{index}", validation.id);
            let name = format!("gate {}", gate.name);
            if let Some(mut span) = self.span(run, &what, name, &text(from), &text(until)) {
                span.attributes.extend([
                    KeyValue::new("klobuk.gate.name", gate.name.clone()),
                    KeyValue::new("klobuk.gate.stage", validation.kind.as_str()),
                    KeyValue::new("klobuk.gate.result", if gate.ok { "pass" } else { "fail" }),
                ]);
                if !gate.ok {
                    span.status = Status::error("fail");
                }
                self.add(span);
            }
            from = until;
        }
        Ok(())
    }

    /// From the time the item of `run` got into the merge queue until `end` took it out.
    fn queue_turn(&mut self, end: &Event, run: &Run) {
        let item = &end.payload["merge_id"];
        let mut entered = None;
        for e in self.history.iter().take_while(|e| e.seq < end.seq) {
            if &e.payload["merge_id"] != item {
                continue;
            }
            if e.kind == "merge.enqueued" || (e.kind == "merge.state" && to(e) == Some("queued")) {
                entered.get_or_insert(e);
            } else if leaves_the_queue(e) {
                entered = None;
            }
        }
        let Some(entered) = entered else {
            return;
        };
        let what = format!("merge/{}", entered.seq);
        if let Some(mut span) = self.span(run, &what, "merge", &entered.ts, &end.ts) {
            let outcome = to(end).unwrap_or_default().to_string();
            if outcome == "failed" {
                span.status = Status::error(outcome.clone());
            }
            span.attributes
                .push(KeyValue::new("klobuk.merge.outcome", outcome));
            self.add(span);
        }
    }

    /// The run as a whole, which `end` finished.
    fn root(&mut self, end: &Event, run: &Run) -> Result<(), StoreError> {
        let Some(created) = self.of_run(&run.id).find(|e| e.kind == "run.created") else {
            return Ok(());
        };
        let lost = self.of_run(&run.id).any(|e| e.kind == RUN_LOST);
        let outcome = match (end.kind.as_str(), to(end)) {
            ("merge.state", Some(merge)) => merge,
            _ if lost => "lost",
            (_, state) => state.unwrap_or_default(),
        };
        self.close(run, &created.ts, &end.ts, outcome)
    }

    /// An attempt that succeeded and never left the merge queue ends when the next one is made: nothing
    /// else will be written of it.
    fn superseded(&mut self, next: &Event, run: &Run) -> Result<(), StoreError> {
        let earlier = self
            .history
            .iter()
            .rfind(|e| e.seq < next.seq && e.issue_id == next.issue_id && e.kind == "run.created");
        let Some(old) = earlier.and_then(|e| e.run_id.as_deref()) else {
            return Ok(());
        };
        let Some(old) = self.store.get_run(old)? else {
            return Ok(());
        };
        let merged = |e: &&Event| leaves_the_queue(e) && matches!(to(e), Some("merged" | "skipped"));
        let events: Vec<&Event> = self.of_run(&old.id).filter(|e| e.seq < next.seq).collect();
        let (Some(first), Some(last)) = (events.first(), events.last()) else {
            return Ok(());
        };
        if old.id == run.id || old.state != RunState::Succeeded || events.iter().any(merged) {
            return Ok(());
        }
        self.close(&old, &first.ts, &last.ts, "superseded")
    }

    /// The root span of `run`.
    fn close(&mut self, run: &Run, from: &str, until: &str, outcome: &str) -> Result<(), StoreError> {
        let Some(mut span) = self.span(run, "run", "run", from, until) else {
            return Ok(());
        };
        match outcome {
            "merged" => span.status = Status::Ok,
            "skipped" | "superseded" => {}
            _ => span.status = Status::error(outcome.to_string()),
        }
        span.attributes
            .push(KeyValue::new("klobuk.run.outcome", outcome.to_string()));
        if let Some(filter) = self.filter {
            if let Some(issue) = self.store.get_issue(&run.issue_id)? {
                span.attributes
                    .push(KeyValue::new("klobuk.content.title", filter.text(&issue.title)));
            }
            if let Some(reason) = &run.exit_reason {
                span.attributes
                    .push(KeyValue::new("klobuk.content.reason", filter.text(reason)));
            }
        }
        self.add(span);
        Ok(())
    }
}

/// A span of a model's session, which Langfuse counts the cost of.
fn generation(span: &mut SpanData, model: Option<&str>) {
    span.attributes
        .push(KeyValue::new("langfuse.observation.type", "generation"));
    if let Some(model) = model {
        span.attributes
            .push(KeyValue::new("gen_ai.request.model", model.to_string()));
    }
}
