//! What `klobuk serve` prints: its reports and messages and, with `--log-format json`, every event
//! of the `events` table as well.
//!
//! The messages of the loop go through [`message`]. Until [`install`] is called, which only the loop
//! does, a message is the plain line on stderr that it always was, so the commands that share the
//! code of the loop print what they printed.
//!
//! A line that cannot be written is dropped: telemetry never stops the factory.

mod events;
pub mod otlp;
#[cfg(test)]
mod tests;

use std::io::Write;
use std::sync::OnceLock;

use klobuk_core::IssueId;
use serde_json::{Map, Value};

pub use events::EventLog;

/// `--log-format` of `klobuk serve`.
#[derive(clap::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LogFormat {
    #[default]
    Text,
    Json,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Info => "info",
            Level::Warn => "warn",
            Level::Error => "error",
        }
    }
}

static FORMAT: OnceLock<LogFormat> = OnceLock::new();

/// Makes this process a loop that writes its lines in `format`.
pub fn install(format: LogFormat) {
    let _ = FORMAT.set(format);
}

/// The format of the loop; `None` in every other command.
pub fn installed() -> Option<LogFormat> {
    FORMAT.get().copied()
}

pub fn info(text: &str) {
    message(Level::Info, None, None, text);
}

pub fn warn(text: &str) {
    message(Level::Warn, None, None, text);
}

pub fn error(text: &str) {
    message(Level::Error, None, None, text);
}

/// A message about an issue or a run: stderr as text, a line of stdout as JSON.
pub fn message(level: Level, issue: Option<&IssueId>, run: Option<&str>, text: &str) {
    otlp::forward(level, issue, run, text);
    match installed() {
        None => eprintln!("{text}"),
        Some(LogFormat::Text) => {
            let _ = writeln!(std::io::stderr().lock(), "{}", stamped(&now(), text));
        }
        Some(LogFormat::Json) => {
            write_line(&message_line(&now(), level, issue, run, text));
        }
    }
}

/// What a report of the loop looks like on stdout. As JSON it is one message.
pub fn report(format: LogFormat, quiet: bool, text: &str) {
    if text.is_empty() {
        return;
    }
    // as JSON the report is a message, which `message` hands on
    if format == LogFormat::Text {
        otlp::forward(Level::Info, None, None, text);
    }
    match format {
        LogFormat::Text if quiet => {}
        LogFormat::Text => {
            let _ = writeln!(std::io::stdout().lock(), "{}", stamped(&now(), text));
        }
        // `-q` suppresses human output, and these lines are JSON
        LogFormat::Json => info(text),
    }
}

/// Whether the line was written; stdout is line-buffered, so a written line has left the process.
fn write_line(line: &Value) -> bool {
    writeln!(std::io::stdout().lock(), "{line}").is_ok()
}

/// The time of a line, in whole seconds: `2026-01-15T14:03:07Z`.
fn now() -> String {
    let t = time::OffsetDateTime::now_utc();
    t.replace_nanosecond(0)
        .unwrap_or(t)
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Every line of `text` with the time in front.
fn stamped(time: &str, text: &str) -> String {
    let lines: Vec<String> = text.lines().map(|l| format!("{time} {l}")).collect();
    lines.join("\n")
}

fn message_line(time: &str, level: Level, issue: Option<&IssueId>, run: Option<&str>, text: &str) -> Value {
    let mut line = Map::new();
    line.insert("time".into(), time.into());
    line.insert("level".into(), level.as_str().into());
    line.insert("message".into(), text.into());
    if let Some(issue) = issue {
        line.insert("issue".into(), issue.as_str().into());
    }
    if let Some(run) = run {
        line.insert("run".into(), run.into());
    }
    Value::Object(line)
}
