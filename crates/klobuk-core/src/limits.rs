//! The usage-limit brake: what the account's subscription limits allow the loop to do.
//!
//! Claude Code hands the limits to the status line command as `rate_limits.five_hour` and
//! `rate_limits.seven_day`, each with `used_percentage` (0 to 100) and `resets_at` (Unix epoch
//! seconds); see <https://code.claude.com/docs/en/statusline>. The object and each window may be
//! absent. This module holds the pure half: the reading, the decision and the texts. The binary reads
//! and writes the file.
//!
//! While no session reports, the binary may ask `claude -p /usage` instead; [`parse_usage`] reads that
//! text, which is prose Claude Code does not document for `-p`.
//!
//! `rate_limits` does not say when the server sent it, and a status line run caused by a timer hands in
//! what the session last received. What tells the two apart is `cost.total_api_duration_ms` ("Total
//! time spent waiting for API responses in milliseconds"): it changes only with a response.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{Date, Duration, Month, OffsetDateTime, Time, Weekday};

use crate::config::LimitsCfg;

/// A session whose status line has not run for this long is forgotten: it has ended.
const SESSION_KEPT_S: i64 = 7 * 86_400;

/// How stale `seen_at` may get before it is written again: an idle session's timer runs change nothing
/// else, and each write is a chance to lose another session's one.
const SEEN_STEP_S: i64 = 3_600;

/// Reset times closer than this name the same window: `/usage` prints them to the minute, and no two
/// windows of one kind reset that close to each other.
const SAME_RESET_S: u64 = 300;

/// How far a reset of `/usage` may lie outside the window it belongs to.
const RESET_SLACK: Duration = Duration::HOUR;

/// Where a window's numbers came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The status line of a running factory session.
    #[default]
    Session,
    /// The headless `/usage` probe.
    Probe,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::Session => "session",
            Source::Probe => "probe",
        }
    }
}

/// One window as it was last seen.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub used_percentage: f64,
    /// Unix epoch seconds.
    pub resets_at: i64,
    /// Unix epoch seconds of the API response the numbers came with, or of the probe.
    pub observed_at: i64,
    #[serde(default)]
    pub source: Source,
}

/// The latest known state of both windows.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Reading {
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    FiveHour,
    Weekly,
}

impl WindowKind {
    pub fn label(self) -> &'static str {
        match self {
            WindowKind::FiveHour => "5-hour",
            WindowKind::Weekly => "weekly",
        }
    }
}

impl Reading {
    /// The windows of a status line input whose API response came at `observed_at`; `None` when it
    /// carries none. A window without both numbers is left out.
    pub fn from_status(input: &Value, observed_at: i64) -> Option<Reading> {
        let window = |name: &str| {
            let w = input.get("rate_limits")?.get(name)?;
            Some(Window {
                used_percentage: w.get("used_percentage")?.as_f64()?,
                resets_at: w.get("resets_at")?.as_f64()? as i64,
                observed_at,
                source: Source::Session,
            })
        };
        let reading = Reading {
            five_hour: window("five_hour"),
            seven_day: window("seven_day"),
        };
        (reading != Reading::default()).then_some(reading)
    }

    /// `self` with what `newer` adds to it, window by window (see [`newest`]). A window `newer` lacks
    /// stays: Claude Code may leave either out, and that says nothing about the limit.
    pub fn updated(self, newer: Reading) -> Reading {
        Reading {
            five_hour: newest(self.five_hour, newer.five_hour),
            seven_day: newest(self.seven_day, newer.seven_day),
        }
    }

    /// `self`, a probe's reading, in the terms of `stored`, so that the rules of [`Reading::updated`]
    /// see the same window where there is one. `/usage` rounds: a reset within a few minutes of the
    /// stored one is the stored one, and a use less than a point below it confirms it.
    pub fn aligned_to(self, stored: &Reading) -> Reading {
        let align = |new: Option<Window>, old: Option<Window>| {
            let (Some(mut new), Some(old)) = (new, old) else {
                return new;
            };
            if new.resets_at.abs_diff(old.resets_at) <= SAME_RESET_S {
                new.resets_at = old.resets_at;
                let below = old.used_percentage - new.used_percentage;
                if below > 0.0 && below < 1.0 {
                    new.used_percentage = old.used_percentage;
                }
            }
            Some(new)
        };
        Reading {
            five_hour: align(self.five_hour, stored.five_hour),
            seven_day: align(self.seven_day, stored.seven_day),
        }
    }

    pub fn window(&self, kind: WindowKind) -> Option<Window> {
        match kind {
            WindowKind::FiveHour => self.five_hour,
            WindowKind::Weekly => self.seven_day,
        }
    }

    /// The window of `kind`, unless it has reset by `now`.
    pub fn valid(&self, kind: WindowKind, now: i64) -> Option<Window> {
        self.window(kind).filter(|w| w.resets_at > now)
    }

    /// The window of `kind` when it says something at `now`: it has not reset, and it is either not
    /// older than the maximum age of `cfg` or at its level (use only grows within a window, so an old
    /// "used up" is still true).
    pub fn counted(&self, kind: WindowKind, cfg: &LimitsCfg, now: i64) -> Option<Window> {
        self.valid(kind, now).filter(|w| {
            at_level(w, reserve(cfg, kind))
                || now - w.observed_at <= i64::from(cfg.max_reading_age_minutes) * 60
        })
    }

    /// When the newest of the windows was read.
    pub fn observed_at(&self) -> Option<i64> {
        [self.five_hour, self.seven_day]
            .into_iter()
            .flatten()
            .map(|w| w.observed_at)
            .max()
    }

    pub fn set(&mut self, kind: WindowKind, window: Window) {
        match kind {
            WindowKind::FiveHour => self.five_hour = Some(window),
            WindowKind::Weekly => self.seven_day = Some(window),
        }
    }
}

/// The truth about one window after `new` was reported next to the stored `old`. A later reset is a new
/// window and an earlier one a past window. Within one window use only rises until the reset, so the
/// higher value is the newer one: a lower value changes nothing, an equal one confirms it.
fn newest(old: Option<Window>, new: Option<Window>) -> Option<Window> {
    let (Some(old), Some(new)) = (old, new) else {
        return new.or(old);
    };
    Some(if new.resets_at != old.resets_at {
        if new.resets_at > old.resets_at {
            new
        } else {
            old
        }
    } else if new.used_percentage > old.used_percentage {
        new
    } else if new.used_percentage < old.used_percentage {
        old
    } else if new.observed_at > old.observed_at {
        // the same numbers again, seen later
        Window {
            observed_at: new.observed_at,
            source: new.source,
            ..old
        }
    } else {
        old
    })
}

/// What the file remembers of one session, to tell a new API response from a timer run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMark {
    /// `cost.total_api_duration_ms` at the latest run that changed it.
    pub api_ms: u64,
    /// When that value was first seen: the time of the response behind the session's `rate_limits`.
    pub answered_at: i64,
    /// When the session's status line last ran, to within an hour.
    pub seen_at: i64,
}

/// The content of the reading's file: the reading, and the sessions that report it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Stored {
    #[serde(flatten)]
    pub reading: Reading,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sessions: BTreeMap<String, SessionMark>,
}

impl Stored {
    /// Takes one status line run at `now`; `false` when it carries no limits. The windows are dated by
    /// the session's latest API response. A session seen for the first time counts as just answered
    /// (`rate_limits` appears only after a session's first response), and so does an input that lacks
    /// `session_id` or the API time, which leaves nothing to compare.
    pub fn report(&mut self, input: &Value, now: i64) -> bool {
        if Reading::from_status(input, now).is_none() {
            return false;
        }
        let answered_at = self.answered_at(input, now);
        if let Some(newer) = Reading::from_status(input, answered_at) {
            self.reading = std::mem::take(&mut self.reading).updated(newer);
        }
        self.sessions
            .retain(|_, m| now.saturating_sub(m.seen_at) <= SESSION_KEPT_S);
        true
    }

    fn answered_at(&mut self, input: &Value, now: i64) -> i64 {
        let session = input.get("session_id").and_then(Value::as_str);
        let api_ms = input
            .get("cost")
            .and_then(|c| c.get("total_api_duration_ms"))
            .and_then(Value::as_f64);
        let (Some(session), Some(api_ms)) = (session, api_ms) else {
            return now;
        };
        let api_ms = api_ms as u64;
        match self.sessions.get_mut(session) {
            // any change, not only growth: a counter that starts again belongs to a new response too
            Some(m) if m.api_ms == api_ms => {
                if now.saturating_sub(m.seen_at) >= SEEN_STEP_S {
                    m.seen_at = now;
                }
                m.answered_at
            }
            _ => {
                let mark = SessionMark {
                    api_ms,
                    answered_at: now,
                    seen_at: now,
                };
                self.sessions.insert(session.to_string(), mark);
                now
            }
        }
    }
}

fn reserve(cfg: &LimitsCfg, kind: WindowKind) -> u32 {
    match kind {
        WindowKind::FiveHour => cfg.five_hour_reserve_pct,
        WindowKind::Weekly => cfg.weekly_reserve_pct,
    }
}

/// Whether the use of `w` has reached 100 minus `reserve`; never with the brake off (`0`).
fn at_level(w: &Window, reserve: u32) -> bool {
    reserve > 0 && w.used_percentage >= 100.0 - f64::from(reserve)
}

/// Why the loop is paused.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pause {
    pub window: WindowKind,
    pub used_percentage: f64,
    pub resets_at: i64,
    /// `limits.after_reset = "wait"`: the reset does not end this pause, the owner does.
    pub until_resumed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Brake {
    /// Nothing is held back.
    Open,
    /// No window with a reset still ahead is known: one session at a time until one reports.
    NoReading,
    /// A window has reached its level: nothing starts and nothing is sent until it resets.
    Paused(Pause),
}

impl Brake {
    /// Whether one more session may start while `active` sessions run.
    pub fn may_start(&self, active: usize) -> bool {
        match self {
            Brake::Open => true,
            Brake::NoReading => active == 0,
            Brake::Paused(_) => false,
        }
    }

    pub fn pause(&self) -> Option<Pause> {
        match self {
            Brake::Paused(p) => Some(*p),
            _ => None,
        }
    }
}

/// What `reading` allows at `now` with the reserves of `cfg`. A reserve of 0 turns that window's brake
/// off; with both off nothing is ever held back. With both windows at their level the one that resets
/// later is reported: that is when the loop goes on.
pub fn judge(reading: Option<&Reading>, cfg: &LimitsCfg, now: i64) -> Brake {
    let kinds = [WindowKind::FiveHour, WindowKind::Weekly];
    if kinds.iter().all(|k| reserve(cfg, *k) == 0) {
        return Brake::Open;
    }
    let mut known = false;
    let mut pause: Option<Pause> = None;
    for kind in kinds {
        let Some(w) = reading.and_then(|r| r.counted(kind, cfg, now)) else {
            continue;
        };
        known = true;
        if at_level(&w, reserve(cfg, kind)) && pause.is_none_or(|p| w.resets_at > p.resets_at) {
            pause = Some(Pause {
                window: kind,
                used_percentage: w.used_percentage,
                resets_at: w.resets_at,
                until_resumed: false,
            });
        }
    }
    match pause {
        Some(p) => Brake::Paused(p),
        None if known => Brake::Open,
        None => Brake::NoReading,
    }
}

/// Whether a window the brake watches has no counted reading at `now`: the moment to probe.
pub fn blind(reading: Option<&Reading>, cfg: &LimitsCfg, now: i64) -> bool {
    [WindowKind::FiveHour, WindowKind::Weekly]
        .into_iter()
        .any(|kind| {
            reserve(cfg, kind) > 0 && reading.and_then(|r| r.counted(kind, cfg, now)).is_none()
        })
}

/// Whether the probe may run again after its last attempt at `last`; never with an interval of 0.
pub fn probe_due(last: Option<i64>, interval_minutes: u32, now: i64) -> bool {
    interval_minutes > 0
        && last.is_none_or(|at| at > now || now - at >= i64::from(interval_minutes) * 60)
}

/// The reading in the text of `claude -p /usage` asked at `asked_at` with its time zone set to UTC:
///
/// ```text
/// Current session: 41% used · 23m of 5h · resets Jan 7, 6:20pm (UTC)
/// Current week (all models): 63% used · day 2 of 7 · resets Jan 12, 12am (UTC)
/// ```
///
/// Both lines or nothing: a line that is missing, doubled or worded otherwise gives `None`, never a
/// guess. The part about the time passed is optional.
pub fn parse_usage(text: &str, asked_at: i64) -> Option<Reading> {
    let now = OffsetDateTime::from_unix_timestamp(asked_at).ok()?;
    let window = |prefix: &str, length: Duration| {
        let mut lines = text.lines().filter_map(|l| l.trim().strip_prefix(prefix));
        let (line, None) = (lines.next()?, lines.next()) else {
            return None;
        };
        usage_window(line, now, length)
    };
    Some(Reading {
        five_hour: Some(window("Current session: ", Duration::hours(5))?),
        seven_day: Some(window("Current week (all models): ", Duration::days(7))?),
    })
}

fn usage_window(line: &str, now: OffsetDateTime, length: Duration) -> Option<Window> {
    let parts: Vec<&str> = line.split(" · ").collect();
    let (used, rest) = parts.split_first()?;
    let (reset, passed) = rest.split_last()?;
    if !passed.iter().all(|p| p.contains(" of ")) {
        return None;
    }
    let used: f64 = used.strip_suffix("% used")?.parse().ok()?;
    let reset = reset.strip_prefix("resets ")?.strip_suffix(" (UTC)")?;
    (used.is_finite() && used >= 0.0).then_some(Window {
        used_percentage: used,
        resets_at: usage_reset(reset, now, length)?,
        observed_at: now.unix_timestamp(),
        source: Source::Probe,
    })
}

/// `Jan 7, 6:20pm` in UTC, in the year that puts it within one window of `length` from `now`.
fn usage_reset(text: &str, now: OffsetDateTime, length: Duration) -> Option<i64> {
    let (date, time) = text.split_once(", ")?;
    let (month, day) = date.split_once(' ')?;
    let month = month_of(month)?;
    let day: u8 = day.parse().ok()?;
    let time = clock(time)?;
    (now.year() - 1..=now.year() + 1)
        .filter_map(|year| Date::from_calendar_date(year, month, day).ok())
        .map(|date| date.with_time(time).assume_utc())
        .find(|t| *t >= now - RESET_SLACK && *t <= now + length + RESET_SLACK)
        .map(OffsetDateTime::unix_timestamp)
}

fn month_of(text: &str) -> Option<Month> {
    Some(match text {
        "Jan" => Month::January,
        "Feb" => Month::February,
        "Mar" => Month::March,
        "Apr" => Month::April,
        "May" => Month::May,
        "Jun" => Month::June,
        "Jul" => Month::July,
        "Aug" => Month::August,
        "Sep" => Month::September,
        "Oct" => Month::October,
        "Nov" => Month::November,
        "Dec" => Month::December,
        _ => return None,
    })
}

/// The window a usage-limit line of Claude Code is about; `None` for any other line. The texts are the
/// account ones of <https://code.claude.com/docs/en/errors>: `You've hit your session limit · resets
/// 3:45pm` and `You've hit your weekly limit · resets Mon 12:00am`.
pub fn limit_window(line: &str) -> Option<WindowKind> {
    let rest = line.replace('’', "'");
    let rest = rest.strip_prefix("You've hit your ")?;
    if rest.starts_with("session limit") {
        Some(WindowKind::FiveHour)
    } else if rest.starts_with("weekly limit") {
        Some(WindowKind::Weekly)
    } else {
        None
    }
}

/// `3:45pm`, `9am`.
fn clock(text: &str) -> Option<Time> {
    let lower = text.to_ascii_lowercase();
    let (digits, pm) = match lower.strip_suffix("pm") {
        Some(d) => (d, true),
        None => (lower.strip_suffix("am")?, false),
    };
    let (hour, minute) = digits.split_once(':').unwrap_or((digits, "0"));
    let hour: u8 = hour.parse().ok().filter(|h| (1..=12).contains(h))?;
    Time::from_hms(hour % 12 + if pm { 12 } else { 0 }, minute.parse().ok()?, 0).ok()
}

fn weekday(text: &str) -> Option<Weekday> {
    Some(match text {
        "Mon" => Weekday::Monday,
        "Tue" => Weekday::Tuesday,
        "Wed" => Weekday::Wednesday,
        "Thu" => Weekday::Thursday,
        "Fri" => Weekday::Friday,
        "Sat" => Weekday::Saturday,
        "Sun" => Weekday::Sunday,
        _ => return None,
    })
}

/// The reset time a limit line names (`resets 3:45pm`, `resets Mon 12:00am`): the first such moment after
/// `now`, read in the offset of `now` (the line shows local time). `None` when the line names none in
/// either form.
pub fn reset_in_message(line: &str, now: OffsetDateTime) -> Option<i64> {
    let mut words = line.split_once("resets ")?.1.split_whitespace();
    let first = words.next()?;
    let (day, time) = match weekday(first) {
        Some(day) => (Some(day), words.next()?),
        None => (None, first),
    };
    let time = clock(time)?;
    (0..=7)
        .map(|ahead| (now + Duration::days(ahead)).replace_time(time))
        .find(|t| *t > now && day.is_none_or(|d| t.weekday() == d))
        .map(OffsetDateTime::unix_timestamp)
}

/// `epoch` in the offset of `now`: `16:05` on the same day, else `03-04 00:00` (no window lasts longer
/// than a week; the short form leaves room for the reading's age on the TUI's header line).
pub fn local_time(epoch: i64, now: OffsetDateTime) -> String {
    let Ok(t) = OffsetDateTime::from_unix_timestamp(epoch) else {
        return "at an unknown time".into();
    };
    let t = t.to_offset(now.offset());
    let clock = format!("{:02}:{:02}", t.hour(), t.minute());
    if t.date() == now.date() {
        clock
    } else {
        format!("{:02}-{:02} {clock}", u8::from(t.month()), t.day())
    }
}

/// The one line the TUI header, the `serve` output and the notification share. It says whether the
/// loop goes on by itself at the reset or waits for the owner.
pub fn pause_text(p: &Pause, now: OffsetDateTime) -> String {
    let used = format!("{} window {:.0}% used", p.window.label(), p.used_percentage);
    if p.until_resumed {
        format!("paused for usage limits until you resume ({used})")
    } else {
        let at = local_time(p.resets_at, now);
        format!("paused for usage limits: {used}, resumes at {at}")
    }
}

/// The time left until a reset: `5 min`, `2 h 05 min` or `6 d 08 h`.
pub fn countdown(seconds: i64) -> String {
    let minutes = seconds.max(0) / 60;
    let (hours, days) = (minutes / 60, minutes / 1_440);
    if days > 0 {
        format!("{days} d {:02} h", hours % 24)
    } else if hours > 0 {
        format!("{hours} h {:02} min", minutes % 60)
    } else if minutes > 0 {
        format!("{minutes} min")
    } else {
        "<1 min".into()
    }
}

/// The length of the 5-hour window, in seconds.
const SESSION_WINDOW_S: i64 = 5 * 3600;

/// When the limit of a usage-limit line is over, for a line that no reading dates: the reset it names,
/// else a session window from `now`. A session reset further away than the window lasts is yesterday's
/// time of day read as tomorrow's, so it has passed.
pub fn resume_after(window: WindowKind, line: &str, now: OffsetDateTime) -> i64 {
    let unix = now.unix_timestamp();
    match reset_in_message(line, now) {
        Some(t) if window == WindowKind::FiveHour && t - unix > SESSION_WINDOW_S => unix,
        Some(t) => t,
        None => unix + SESSION_WINDOW_S,
    }
}
