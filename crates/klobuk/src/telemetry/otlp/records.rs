//! The log records of events and messages, and their export.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use futures_executor::block_on;
use klobuk_core::redact::{redact_home_paths, redact_watched_words};
use klobuk_core::{Event, IssueId};
use opentelemetry::logs::{AnyValue, LogRecord as _, Logger as _, LoggerProvider as _, Severity};
use opentelemetry::{InstrumentationScope, Key, KeyValue};
use opentelemetry_otlp::{LogExporter, WithExportConfig as _};
use opentelemetry_sdk::logs::{LogBatch, LogExporter as _, SdkLogRecord, SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::Resource;
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::super::{events, Level};
use super::Outcome;
use crate::ctx::Private;

/// The texts of an event that `include_content` adds, per kind. A field that is in neither this list
/// nor `events::ALLOWED` never leaves.
const CONTENT: &[(&str, &[&str])] = &[
    ("hook.denied", &["file"]),
    ("issue.created", &["title"]),
    ("merge.review_start_failed", &["cause"]),
    ("merge.sent_back", &["file"]),
    ("review.checklist_failed", &["cause"]),
    ("review.line_unread", &["line"]),
    ("run.fix_sent_back", &["headline", "file"]),
    ("run.state", &["reason"]),
    ("run.stop", &["last_assistant_message"]),
    ("run.verified", &["gates"]),
];

/// The name of the repository's directory.
pub(super) fn repository(root: &Path) -> String {
    root.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(super) fn resource(root: &Path) -> Resource {
    Resource::builder()
        .with_service_name("klobuk")
        .with_attributes([
            KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
            KeyValue::new("service.instance.id", uuid::Uuid::new_v4().to_string()),
            KeyValue::new("vcs.repository.name", repository(root)),
        ])
        .build()
}

/// A message of the loop, as it was said.
pub(super) struct Message {
    at: SystemTime,
    level: Level,
    issue: Option<String>,
    run: Option<String>,
    text: String,
}

impl Message {
    pub(super) fn new(level: Level, issue: Option<&IssueId>, run: Option<&str>, text: &str) -> Message {
        Message {
            at: SystemTime::now(),
            level,
            issue: issue.map(|i| i.as_str().to_string()),
            run: run.map(str::to_string),
            text: text.to_string(),
        }
    }
}

/// The filter a text passes before it leaves.
pub(super) struct Filter {
    homes: Vec<String>,
    private: Private,
}

impl Filter {
    /// `None`, and no text leaves, without `include_content` or when the private file cannot be read.
    pub(super) fn load(include_content: bool) -> Option<Filter> {
        if !include_content {
            return None;
        }
        let private = Private::load().ok()?;
        let homes = ["USERPROFILE", "HOME"]
            .iter()
            .filter_map(std::env::var_os)
            .map(|h| h.to_string_lossy().into_owned())
            .collect();
        Some(Filter { homes, private })
    }

    pub(super) fn text(&self, text: &str) -> String {
        let homes: Vec<&str> = self.homes.iter().map(String::as_str).collect();
        let text = redact_home_paths(text, &homes);
        redact_watched_words(&text, &self.private.words()).into_owned()
    }

    /// `value` with every string and every key of it filtered.
    fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(s) => self.text(s).into(),
            Value::Array(items) => items.iter().map(|v| self.value(v)).collect(),
            Value::Object(map) => map
                .iter()
                .map(|(k, v)| (self.text(k), self.value(v)))
                .collect::<serde_json::Map<_, _>>()
                .into(),
            other => other.clone(),
        }
    }
}

fn any(value: &Value) -> AnyValue {
    match value {
        Value::Bool(b) => AnyValue::Boolean(*b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => AnyValue::Int(i),
            None => AnyValue::Double(n.as_f64().unwrap_or_default()),
        },
        Value::String(s) => AnyValue::String(s.clone().into()),
        other => AnyValue::String(other.to_string().into()),
    }
}

fn severity(level: &str) -> (Severity, &'static str) {
    match level {
        "error" => (Severity::Error, "error"),
        "warn" => (Severity::Warn, "warn"),
        _ => (Severity::Info, "info"),
    }
}

/// Why the receiver will not take these records, however often it is asked: it refuses what they
/// hold or their size. Every other failure can pass, also a wrong key or address. The exporter gives
/// its errors as text only.
pub(super) fn refused_for_good(error: &str) -> Option<&'static str> {
    [
        ("status code: 400", "HTTP 400"),
        ("status code: 413", "HTTP 413"),
        ("status code: 422", "HTTP 422"),
        // the limit of the exporter itself
        ("exceeding the configured limit", "too large"),
    ]
    .iter()
    .find(|(said, _)| error.contains(said))
    .map(|(_, why)| *why)
}

pub(super) struct Sender {
    exporter: LogExporter,
    /// Makes the records; nothing is emitted through it.
    logger: SdkLogger,
    scope: InstrumentationScope,
    outcome: Outcome,
    abandoned: Arc<AtomicBool>,
}

impl Sender {
    pub(super) fn new(
        resource: &Resource,
        outcome: Outcome,
        abandoned: Arc<AtomicBool>,
    ) -> Result<Sender, ()> {
        let mut exporter = LogExporter::builder()
            .with_http()
            .with_protocol(super::protocol("LOGS"))
            .build()
            .map_err(drop)?;
        exporter.set_resource(resource);
        Ok(Sender {
            exporter,
            logger: SdkLoggerProvider::builder().build().logger("klobuk"),
            scope: InstrumentationScope::builder("klobuk").build(),
            outcome,
            abandoned,
        })
    }

    pub(super) fn events(&self, events: &[Event], filter: Option<&Filter>) -> bool {
        let records: Vec<_> = events.iter().map(|e| self.event(e, filter)).collect();
        self.export(&records)
    }

    pub(super) fn messages(&self, messages: &[Message], filter: Option<&Filter>) -> bool {
        let records: Vec<_> = messages.iter().map(|m| self.message(m, filter)).collect();
        self.export(&records)
    }

    /// The record of an event: what its JSON line holds, and with a filter its texts.
    fn event(&self, e: &Event, filter: Option<&Filter>) -> SdkLogRecord {
        let line = events::line(e);
        let mut record = self.logger.create_log_record();
        if let Ok(at) = OffsetDateTime::parse(&e.ts, &Rfc3339) {
            record.set_timestamp(at.into());
        }
        record.set_observed_timestamp(SystemTime::now());
        let (number, text) = severity(line["level"].as_str().unwrap_or_default());
        record.set_severity_number(number);
        record.set_severity_text(text);
        record.set_body(AnyValue::String(e.kind.clone().into()));
        record.add_attribute("klobuk.event.kind", e.kind.clone());
        record.add_attribute("klobuk.event.seq", e.seq as i64);
        for name in ["issue", "run"] {
            if let Some(id) = line[name].as_str() {
                record.add_attribute(Key::new(format!("klobuk.{name}")), id.to_string());
            }
        }
        if let Some(fields) = line["fields"].as_object() {
            for (name, value) in fields {
                record.add_attribute(Key::new(format!("klobuk.field.{name}")), any(value));
            }
        }
        let texts = CONTENT.iter().find(|(kind, _)| *kind == e.kind);
        if let (Some(filter), Some((_, names))) = (filter, texts) {
            for name in *names {
                if let Some(value) = e.payload.get(name).filter(|v| !v.is_null()) {
                    let value = any(&filter.value(value));
                    record.add_attribute(Key::new(format!("klobuk.content.{name}")), value);
                }
            }
        }
        record
    }

    /// A message is free text: without a filter it goes out with its level, issue and run only.
    fn message(&self, m: &Message, filter: Option<&Filter>) -> SdkLogRecord {
        let mut record = self.logger.create_log_record();
        record.set_timestamp(m.at);
        record.set_observed_timestamp(SystemTime::now());
        let (number, text) = severity(m.level.as_str());
        record.set_severity_number(number);
        record.set_severity_text(text);
        if let Some(filter) = filter {
            record.set_body(AnyValue::String(filter.text(&m.text).into()));
        }
        if let Some(issue) = &m.issue {
            record.add_attribute("klobuk.issue", issue.clone());
        }
        if let Some(run) = &m.run {
            record.add_attribute("klobuk.run", run.clone());
        }
        record
    }

    /// Whether these records are done with: taken, or refused for good. Refused records are sent in
    /// halves until the ones the receiver will not take are alone.
    fn export(&self, records: &[SdkLogRecord]) -> bool {
        if self.abandoned.load(Ordering::Relaxed) {
            return false;
        }
        let batch: Vec<_> = records.iter().map(|r| (r, &self.scope)).collect();
        let Err(error) = block_on(self.exporter.export(LogBatch::new(&batch))) else {
            self.outcome.record(true);
            return true;
        };
        let Some(why) = refused_for_good(&error.to_string()) else {
            self.outcome.record(false);
            return false;
        };
        if records.len() > 1 {
            let (first, rest) = records.split_at(records.len() / 2);
            return self.export(first) && self.export(rest);
        }
        self.outcome.left_behind(why);
        true
    }
}
