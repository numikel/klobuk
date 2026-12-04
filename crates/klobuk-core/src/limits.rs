//! The usage-limit brake: what the account's subscription limits allow the loop to do.
//!
//! Claude Code hands the limits to the status line command as `rate_limits.five_hour` and
//! `rate_limits.seven_day`, each with `used_percentage` (0 to 100) and `resets_at` (Unix epoch
//! seconds); see <https://code.claude.com/docs/en/statusline>. The object and each window may be
//! absent. This module holds the pure half: the reading, the decision and the texts. The binary reads
//! and writes the file.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{Duration, OffsetDateTime, Time, Weekday};

use crate::config::LimitsCfg;

/// One window as it was last seen.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub used_percentage: f64,
    /// Unix epoch seconds.
    pub resets_at: i64,
    /// Unix epoch seconds.
    pub observed_at: i64,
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
    /// The windows of a status line input observed at `now`; `None` when it carries none. A window
    /// without both numbers is left out.
    pub fn from_status(input: &Value, now: i64) -> Option<Reading> {
        let window = |name: &str| {
            let w = input.get("rate_limits")?.get(name)?;
            Some(Window {
                used_percentage: w.get("used_percentage")?.as_f64()?,
                resets_at: w.get("resets_at")?.as_f64()? as i64,
                observed_at: now,
            })
        };
        let reading = Reading {
            five_hour: window("five_hour"),
            seven_day: window("seven_day"),
        };
        (reading != Reading::default()).then_some(reading)
    }

    /// `self` with every window `newer` has. A window `newer` lacks stays: Claude Code may leave either
    /// out, and that says nothing about the limit.
    pub fn updated(self, newer: Reading) -> Reading {
        Reading {
            five_hour: newer.five_hour.or(self.five_hour),
            seven_day: newer.seven_day.or(self.seven_day),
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
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Pause {
    pub window: WindowKind,
    pub used_percentage: f64,
    pub resets_at: i64,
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
            });
        }
    }
    match pause {
        Some(p) => Brake::Paused(p),
        None if known => Brake::Open,
        None => Brake::NoReading,
    }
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

/// The one line the TUI header, the `serve` output and the notification share.
pub fn pause_text(p: &Pause, now: OffsetDateTime) -> String {
    format!(
        "paused for usage limits: {} window {:.0}% used, resets {}",
        p.window.label(),
        p.used_percentage,
        local_time(p.resets_at, now)
    )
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
