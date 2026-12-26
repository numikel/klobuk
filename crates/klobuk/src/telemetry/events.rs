//! The events of the store as log lines: what of an event may leave, and where the loop has got to.

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use klobuk_core::{Event, IssueStore, StoreError};
use serde_json::{Map, Value};

use super::Level::{self, Error, Info, Warn};

/// Every kind of event the code writes, its level and the fields of its payload that may leave. A
/// field is listed only when it holds a number, a flag, a name from a fixed set or from the config,
/// an id or a commit: never a text somebody wrote, a path, a command or its output. A kind that is
/// not here, and a field that is not listed, go out without their details.
#[rustfmt::skip]
pub(super) const ALLOWED: &[(&str, Level, &[&str])] = &[
    ("attention.reminded", Info, &["kind", "age_minutes", "immediate"]),
    ("claim.released", Info, &[]),
    ("claim.taken", Info, &[]),
    ("comment.added", Info, &["comment_id", "type"]),
    ("config.changed", Info, &["key"]),
    ("dep.added", Info, &["on"]),
    ("dep.removed", Info, &["on"]),
    ("dialog.asked", Info, &["tool_use_id", "mode"]),
    ("dialog.closed", Info, &["ids", "interrupted"]),
    ("dialog.returned", Info, &["tool_use_id"]),
    ("hook.denied", Warn, &["tool", "reason"]),
    ("issue.created", Info, &[]),
    ("issue.demoted", Info, &["from", "to", "waits_for"]),
    ("issue.status", Info, &["from", "to", "reason"]),
    ("issue.updated", Info, &[]),
    ("limits.paused", Warn, &[]),
    ("limits.resumed", Info, &[]),
    ("merge.clean_deferred", Warn, &["kind"]),
    ("merge.clean_refused", Warn, &["kind"]),
    ("merge.cleaned", Info, &["kind"]),
    ("merge.enqueued", Info, &["merge_id", "branch"]),
    ("merge.extra_round", Info, &["round", "max_rounds"]),
    ("merge.gate_rerun", Info, &["merge_id", "attempt", "head", "gate", "reason", "limit_s"]),
    ("merge.gate_rerun_foreign", Info, &["gate", "branch"]),
    ("merge.gates_reused", Info, &["merge_id", "attempt", "head", "gates"]),
    ("merge.main_check_pending", Info, &["branch", "head"]),
    ("merge.main_checked", Info, &["head", "covered_by", "skipped"]),
    ("merge.main_red", Error, &["head", "branch", "gate", "exit_code"]),
    ("merge.merged", Info, &["head", "branch"]),
    ("merge.parked", Warn, &["merge_id", "branch"]),
    ("merge.pr_opened", Info, &["number"]),
    ("merge.recovered", Info, &["from"]),
    ("merge.requeued", Info, &["reason", "branch"]),
    ("merge.retried", Info, &["from"]),
    ("merge.review_approved", Info, &["patch_id", "branch"]),
    ("merge.review_held", Info, &["after_comment", "round", "lost_reviewer"]),
    ("merge.review_skipped", Info, &["patch_id", "branch"]),
    ("merge.review_start_failed", Warn, &[]),
    ("merge.review_started", Info, &["after_comment", "round"]),
    ("merge.sent_back", Info, &["kind", "round", "head"]),
    ("merge.state", Info, &["merge_id", "from", "to"]),
    ("merge.unparked", Info, &["merge_id", "branch"]),
    ("permission.answered", Info, &["id", "state"]),
    ("permission.asked", Info, &["id", "tool", "state"]),
    ("review.checklist_failed", Warn, &[]),
    ("review.line_unread", Warn, &["round", "comment_id"]),
    ("plan.failed", Error, &["plan", "dry_run", "code"]),
    ("plan.finished", Info, &["plan", "dry_run", "epic", "created", "skipped", "seconds", "cost_usd"]),
    ("plan.started", Info, &["plan", "dry_run", "steps", "names"]),
    ("plan.step_ended", Info, &["plan", "dry_run", "step", "number", "of", "ok", "seconds", "cost_usd"]),
    ("plan.step_started", Info, &["plan", "dry_run", "step", "number", "of"]),
    ("run.answer_sent", Info, &["comment_id"]),
    ("run.answer_unsent", Warn, &["comment_id"]),
    ("run.api_error", Warn, &["tool_calls", "resends", "what", "due_at", "gave_up"]),
    ("run.api_resend", Info, &["tool_calls", "resends", "what", "due_at", "gave_up"]),
    ("run.auto_finished", Info, &["sent_back_head"]),
    ("run.budget_raised", Info, &["old", "new", "state"]),
    ("run.cost_offset", Info, &["usd"]),
    ("run.created", Info, &["attempt", "runtime"]),
    ("run.fix_delivered", Info, &[]),
    ("run.fix_sent_back", Info, &["kind", "round", "head"]),
    ("run.go_on", Info, &["sent"]),
    ("run.limit_continued", Info, &["tool_calls"]),
    ("run.limit_paused", Warn, &["window", "tool_calls", "resume_at"]),
    ("run.lost", Warn, &[]),
    ("run.owner_wait", Info, &["comment_id"]),
    ("run.prompt_resubmitted", Info, &["what"]),
    ("run.prompt_unconfirmed", Warn, &["what"]),
    ("run.prompt_unsent", Warn, &["what"]),
    ("run.reopen_failed", Warn, &[]),
    ("run.reopened", Info, &["reason", "session_id", "go_on"]),
    ("run.reopening", Info, &["reason", "session_id", "go_on", "pid"]),
    ("run.reply_reopened", Info, &["head"]),
    ("run.start_retry", Warn, &["workspace_id"]),
    ("run.state", Info, &["from", "to"]),
    ("run.stop", Info, &["stop_hook_active", "waits_for_own_work"]),
    ("run.turn_held", Info, &["tool_calls"]),
    ("run.verified", Info, &["head"]),
    ("run.verify_rerun", Info, &["head", "gate", "reason", "limit_s"]),
    ("start.cut_off", Warn, &[]),
    ("store.imported", Info, &["issues_created", "issues_updated", "deps", "comments", "skipped"]),
    ("validation.recorded", Info, &["id", "kind", "attempt", "ok"]),
    ("workspace.close_failed", Warn, &["workspace_id"]),
    ("workspace.closed", Info, &["workspace_id"]),
    ("workspace.left_open", Warn, &["workspace_id"]),
];

/// The level of an event: that of its kind, raised for a state that is bad news.
fn level(kind: &str, fields: &Map<String, Value>, listed: Level) -> Level {
    if !matches!(kind, "run.state" | "merge.state") {
        return listed;
    }
    match fields.get("to").and_then(Value::as_str) {
        Some("failed") => Error,
        Some("blocked" | "stalled" | "over_budget") => Warn,
        _ => listed,
    }
}

/// The line of one event. The actor is left out: the worker of a claim is free text.
pub(super) fn line(e: &Event) -> Value {
    let (listed, allowed) = ALLOWED
        .iter()
        .find(|(kind, ..)| *kind == e.kind)
        .map_or((Info, &[][..]), |(_, level, fields)| (*level, *fields));
    let mut fields = Map::new();
    for name in allowed {
        if let Some(v) = e.payload.get(name).filter(|v| !v.is_null()) {
            fields.insert((*name).to_string(), v.clone());
        }
    }
    let mut line = Map::new();
    line.insert("time".into(), e.ts.as_str().into());
    line.insert("level".into(), level(&e.kind, &fields, listed).as_str().into());
    line.insert("kind".into(), e.kind.as_str().into());
    line.insert("seq".into(), e.seq.into());
    if let Some(issue) = &e.issue_id {
        line.insert("issue".into(), issue.as_str().into());
    }
    if let Some(run) = &e.run_id {
        line.insert("run".into(), run.as_str().into());
    }
    if !fields.is_empty() {
        line.insert("fields".into(), fields.into());
    }
    Value::Object(line)
}

/// What the follower reads of the store.
pub(super) trait Source {
    fn since(&self, seq: u64, limit: usize) -> Result<Vec<Event>, StoreError>;
}

impl<T: IssueStore> Source for T {
    fn since(&self, seq: u64, limit: usize) -> Result<Vec<Event>, StoreError> {
        self.events_since(seq, limit)
    }
}

/// Where the JSON output has got to, under the root of the repository.
const CURSOR_FILE: &str = ".factory/runs/log.cursor";
const PAGE: usize = 500;

/// The last event that was written out: its number, and its time, which tells a database that was
/// made again from the one the number was taken from.
#[derive(Clone, Debug, Default, PartialEq)]
struct Position {
    seq: u64,
    ts: String,
}

/// Follows the `events` table for the JSON output.
pub struct EventLog {
    path: PathBuf,
    /// Whether the position is kept for the next start.
    keep: bool,
    /// The position file, once it could be opened.
    file: Option<File>,
    /// What the position file held; `None` until it could be read.
    saved: Option<Option<Position>>,
    /// The last event that went out; `None` until the file and the store could be read.
    at: Option<Position>,
    warned: bool,
}

impl EventLog {
    /// Goes on where the last start with the same root stopped, else at the newest event. With
    /// `keep` false the position is read and never written: another loop owns it.
    pub fn open(store: &impl IssueStore, root: &Path, keep: bool) -> EventLog {
        EventLog::open_on(store, root, keep)
    }

    /// Writes the events that are new since the last call to stdout.
    pub fn drain(&mut self, store: &impl IssueStore) {
        self.drain_to(store, &mut super::write_line);
    }

    pub(super) fn open_on(store: &impl Source, root: &Path, keep: bool) -> EventLog {
        EventLog::open_at(store, root.join(CURSOR_FILE), keep)
    }

    /// A follower with the position file `path`: each output has its own.
    pub(super) fn open_at(store: &impl Source, path: PathBuf, keep: bool) -> EventLog {
        let mut log = EventLog {
            path,
            keep,
            file: None,
            saved: None,
            at: None,
            warned: false,
        };
        match log.position(store) {
            Ok(at) => log.save(&at),
            Err(e) => log.warn(&e),
        }
        log
    }

    /// Hands `out` the lines of the events that are new since the last call. One that `out` could not
    /// write stays new.
    pub(super) fn drain_to(&mut self, store: &impl Source, out: &mut dyn FnMut(&Value) -> bool) {
        if let Err(e) = self.follow(store, out) {
            self.warn(&e);
        }
    }

    /// Hands `send` the new events a page at a time. A page that `send` could not deliver stays new,
    /// and `false` says so.
    pub(super) fn drain_pages(
        &mut self,
        store: &impl Source,
        send: &mut dyn FnMut(&[Event]) -> bool,
    ) -> bool {
        match self.pages(store, send) {
            Ok(sent) => sent,
            Err(e) => {
                self.warn(&e);
                true
            }
        }
    }

    fn pages(&mut self, store: &impl Source, send: &mut dyn FnMut(&[Event]) -> bool) -> Result<bool, String> {
        let mut at = self.position(store)?;
        self.save(&at);
        loop {
            let page = store.since(at.seq, PAGE).map_err(cannot_read_events)?;
            let Some(last) = page.last() else {
                return Ok(true);
            };
            if !send(&page) {
                return Ok(false);
            }
            at = Position {
                seq: last.seq,
                ts: last.ts.clone(),
            };
            self.at = Some(at.clone());
            self.save(&at);
        }
    }

    /// Where to go on. What cannot be read now is tried again at the next call: only a position file
    /// that is not there, or holds no event of this store, starts at the newest event.
    fn position(&mut self, store: &impl Source) -> Result<Position, String> {
        if let Some(at) = &self.at {
            return Ok(at.clone());
        }
        let saved = match &self.saved {
            Some(saved) => saved.clone(),
            None => {
                let saved =
                    read(&self.path).map_err(|e| format!("cannot read the position of the log: {e}"))?;
                self.saved = Some(saved.clone());
                saved
            }
        };
        let at = resume(store, saved).map_err(cannot_read_events)?;
        self.at = Some(at.clone());
        Ok(at)
    }

    fn follow(&mut self, store: &impl Source, out: &mut dyn FnMut(&Value) -> bool) -> Result<(), String> {
        let mut at = self.position(store)?;
        // kept before the first line: a position that could not be saved at the start
        self.save(&at);
        loop {
            let page = store.since(at.seq, PAGE).map_err(cannot_read_events)?;
            if page.is_empty() {
                return Ok(());
            }
            for e in page {
                if !out(&line(&e)) {
                    return Ok(());
                }
                at = Position { seq: e.seq, ts: e.ts };
                // at once: a later read that fails must not bring this line back
                self.at = Some(at.clone());
                self.save(&at);
            }
        }
    }

    fn save(&mut self, at: &Position) {
        if !self.keep {
            return;
        }
        if self.file.is_none() {
            match create(&self.path) {
                Ok(file) => self.file = Some(file),
                Err(e) => return self.warn(&format!("cannot keep the position of the log: {e}")),
            }
        }
        let Some(file) = &mut self.file else {
            return;
        };
        // one short write of a fixed width, so a shorter number leaves nothing of a longer one
        let record = format!("{:<63}\n", format!("{} {}", at.seq, at.ts));
        let wrote = file
            .seek(SeekFrom::Start(0))
            .and_then(|_| file.write_all(record.as_bytes()));
        if let Err(e) = wrote {
            self.warn(&format!("cannot keep the position of the log: {e}"));
        }
    }

    /// Once: a store or a disk that fails does so at every tick.
    fn warn(&mut self, what: &str) {
        if !self.warned {
            self.warned = true;
            super::warn(&format!("klobuk serve: {what}"));
        }
    }
}

fn cannot_read_events(e: StoreError) -> String {
    format!("cannot read the events: {e}")
}

/// What the position file holds; `None` when there is none, or when it holds no position.
fn read(path: &Path) -> std::io::Result<Option<Position>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(parse(&String::from_utf8_lossy(&bytes))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Opens the position file to write it; not truncated, since it is overwritten in place.
fn create(path: &Path) -> std::io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn parse(record: &str) -> Option<Position> {
    let mut parts = record.split_whitespace();
    Some(Position {
        seq: parts.next()?.parse().ok()?,
        ts: parts.next().unwrap_or_default().to_string(),
    })
}

/// `saved` when the store still holds that event, else the newest event of the store.
fn resume(store: &impl Source, saved: Option<Position>) -> Result<Position, StoreError> {
    if let Some(saved) = saved {
        if saved.seq == 0 {
            return Ok(saved);
        }
        let there = store.since(saved.seq - 1, 1)?;
        if there
            .first()
            .is_some_and(|e| e.seq == saved.seq && e.ts == saved.ts)
        {
            return Ok(saved);
        }
    }
    let mut at = Position::default();
    while let Some(e) = store.since(at.seq, PAGE)?.pop() {
        at = Position { seq: e.seq, ts: e.ts };
    }
    Ok(at)
}
