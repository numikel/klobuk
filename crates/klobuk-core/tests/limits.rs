//! The usage-limit brake, on invented readings.

use klobuk_core::config::{AfterReset, LimitsCfg};
use klobuk_core::limits::*;
use klobuk_core::Config;
use serde_json::json;
use time::macros::datetime;

const NOW: i64 = 1_900_000_000;
const LATER: i64 = NOW + 3_600;
const MUCH_LATER: i64 = NOW + 400_000;

fn window(used: f64, resets_at: i64) -> Window {
    Window {
        used_percentage: used,
        resets_at,
        observed_at: NOW - 5,
        source: Source::Session,
    }
}

fn reading(five: Option<f64>, week: Option<f64>) -> Reading {
    Reading {
        five_hour: five.map(|u| window(u, LATER)),
        seven_day: week.map(|u| window(u, MUCH_LATER)),
    }
}

fn brake(r: &Reading) -> Brake {
    judge(Some(r), &LimitsCfg::default(), NOW)
}

fn paused(window: WindowKind, used: f64, resets_at: i64) -> Brake {
    Brake::Paused(Pause {
        window,
        used_percentage: used,
        resets_at,
        until_resumed: false,
    })
}

#[test]
fn both_reserves_default_to_ten_and_values_outside_0_to_50_are_rejected() {
    let c = Config::from_toml("").unwrap();
    assert_eq!(
        (c.limits.five_hour_reserve_pct, c.limits.weekly_reserve_pct),
        (10, 10)
    );
    let c = Config::from_toml("[limits]\nfive_hour_reserve_pct = 0\nweekly_reserve_pct = 50\n").unwrap();
    assert_eq!(
        (c.limits.five_hour_reserve_pct, c.limits.weekly_reserve_pct),
        (0, 50)
    );
    for bad in [
        "five_hour_reserve_pct = 51",
        "weekly_reserve_pct = 51",
        "five_hour_reserve_pct = -1",
        "weekly_reserve_pct = 2.5",
    ] {
        assert!(Config::from_toml(&format!("[limits]\n{bad}\n")).is_err(), "{bad}");
    }
    let template = Config::from_toml(Config::default_toml()).unwrap();
    assert_eq!(template.limits, LimitsCfg::default());
    assert!(Config::default_toml().contains("[limits]"));
}

#[test]
fn a_window_brakes_at_and_above_100_minus_its_reserve_and_not_below() {
    assert_eq!(brake(&reading(Some(89.9), Some(20.0))), Brake::Open);
    assert_eq!(
        brake(&reading(Some(90.0), Some(20.0))),
        paused(WindowKind::FiveHour, 90.0, LATER)
    );
    assert_eq!(
        brake(&reading(Some(97.5), Some(20.0))),
        paused(WindowKind::FiveHour, 97.5, LATER)
    );
    assert_eq!(brake(&reading(Some(20.0), Some(89.9))), Brake::Open);
    assert_eq!(
        brake(&reading(Some(20.0), Some(90.0))),
        paused(WindowKind::Weekly, 90.0, MUCH_LATER)
    );
    assert_eq!(
        brake(&reading(Some(20.0), Some(100.0))),
        paused(WindowKind::Weekly, 100.0, MUCH_LATER)
    );
}

#[test]
fn each_window_has_its_own_reserve_and_zero_turns_it_off() {
    let cfg = |five, week| LimitsCfg {
        five_hour_reserve_pct: five,
        weekly_reserve_pct: week,
        ..LimitsCfg::default()
    };
    let r = reading(Some(80.0), Some(80.0));
    assert_eq!(judge(Some(&r), &cfg(10, 10), NOW), Brake::Open);
    assert_eq!(
        judge(Some(&r), &cfg(20, 10), NOW),
        paused(WindowKind::FiveHour, 80.0, LATER)
    );
    assert_eq!(
        judge(Some(&r), &cfg(10, 20), NOW),
        paused(WindowKind::Weekly, 80.0, MUCH_LATER)
    );
    let full = reading(Some(100.0), Some(100.0));
    assert_eq!(
        judge(Some(&full), &cfg(0, 10), NOW),
        paused(WindowKind::Weekly, 100.0, MUCH_LATER)
    );
    assert_eq!(
        judge(Some(&full), &cfg(10, 0), NOW),
        paused(WindowKind::FiveHour, 100.0, LATER)
    );
    assert_eq!(judge(Some(&full), &cfg(0, 0), NOW), Brake::Open);
    assert_eq!(
        judge(None, &cfg(0, 0), NOW),
        Brake::Open,
        "with both brakes off a missing reading restricts nothing"
    );
}

#[test]
fn with_both_windows_at_their_level_the_later_reset_is_the_one_waited_for() {
    assert_eq!(
        brake(&reading(Some(95.0), Some(93.0))),
        paused(WindowKind::Weekly, 93.0, MUCH_LATER)
    );
}

#[test]
fn a_window_whose_reset_has_passed_is_void() {
    let mut r = reading(Some(100.0), Some(10.0));
    // read just before the first reset, so that age plays no part here
    r.seven_day.as_mut().unwrap().observed_at = LATER - 5;
    assert_eq!(judge(Some(&r), &LimitsCfg::default(), LATER), Brake::Open);
    assert_eq!(
        judge(Some(&r), &LimitsCfg::default(), LATER - 1),
        paused(WindowKind::FiveHour, 100.0, LATER)
    );
    assert_eq!(
        judge(Some(&r), &LimitsCfg::default(), MUCH_LATER),
        Brake::NoReading,
        "both windows have reset"
    );
}

#[test]
fn no_reading_allows_one_session_at_a_time() {
    for none in [None, Some(&Reading::default())] {
        let b = judge(none, &LimitsCfg::default(), NOW);
        assert_eq!(b, Brake::NoReading);
        assert!(b.may_start(0));
        assert!(!b.may_start(1));
    }
    assert!(Brake::Open.may_start(7));
    assert!(!paused(WindowKind::Weekly, 95.0, LATER).may_start(0));
}

#[test]
fn the_status_line_input_gives_both_windows_with_the_observation_time() {
    // the shape of https://code.claude.com/docs/en/statusline, the numbers invented
    let input = json!({
        "rate_limits": {
            "five_hour": { "used_percentage": 23.5, "resets_at": LATER },
            "seven_day": { "used_percentage": 41, "resets_at": MUCH_LATER },
            "spend_limit": { "used_percentage": 99.0, "resets_at": MUCH_LATER }
        }
    });
    let r = Reading::from_status(&input, NOW).unwrap();
    assert_eq!(
        r.five_hour,
        Some(Window {
            used_percentage: 23.5,
            resets_at: LATER,
            observed_at: NOW,
            source: Source::Session,
        })
    );
    assert_eq!(r.seven_day.unwrap().used_percentage, 41.0);
}

#[test]
fn an_input_without_limits_gives_no_reading_and_a_half_window_is_left_out() {
    for input in [
        json!({}),
        json!({ "rate_limits": null }),
        json!({ "rate_limits": {} }),
        json!({ "rate_limits": { "five_hour": { "used_percentage": 5 } } }),
        json!({ "rate_limits": { "five_hour": { "resets_at": LATER } } }),
        json!({ "rate_limits": { "seven_day": { "used_percentage": "5", "resets_at": LATER } } }),
    ] {
        assert_eq!(Reading::from_status(&input, NOW), None, "{input}");
    }
    let one = json!({ "rate_limits": { "seven_day": { "used_percentage": 5, "resets_at": LATER } } });
    let r = Reading::from_status(&one, NOW).unwrap();
    assert!(r.five_hour.is_none() && r.seven_day.is_some());
}

#[test]
fn a_newer_reading_replaces_the_windows_it_has_and_keeps_the_others() {
    let old = reading(Some(10.0), Some(95.0));
    let newer = reading(Some(30.0), None);
    let merged = old.clone().updated(newer);
    assert_eq!(merged.five_hour.unwrap().used_percentage, 30.0);
    assert_eq!(
        merged.seven_day, old.seven_day,
        "an absent window erases no brake"
    );
}

#[test]
fn the_account_limit_messages_are_recognised_and_other_text_is_not() {
    // texts from https://code.claude.com/docs/en/errors
    assert_eq!(
        limit_window("You've hit your session limit · resets 3:45pm"),
        Some(WindowKind::FiveHour)
    );
    assert_eq!(
        limit_window("You've hit your weekly limit · resets Mon 12:00am"),
        Some(WindowKind::Weekly)
    );
    assert_eq!(
        limit_window("You’ve hit your session limit"),
        Some(WindowKind::FiveHour)
    );
    for other in [
        "You've used 85% of your session limit · resets 3:45pm",
        "You've hit your Opus limit · resets 3:45pm",
        "You've hit your monthly spend limit · raise it",
        "API Error: Server is temporarily limiting requests (not your usage limit)",
        "The test says: You've hit your session limit",
    ] {
        assert_eq!(limit_window(other), None, "{other}");
    }
}

#[test]
fn the_reset_time_of_a_message_is_the_next_such_local_time() {
    // a Friday, local time two hours ahead of UTC
    let now = datetime!(2030-03-01 14:00 +2);
    let at = |line: &str| reset_in_message(line, now);
    let ts = |t: time::OffsetDateTime| Some(t.unix_timestamp());
    assert_eq!(
        at("You've hit your session limit · resets 3:45pm"),
        ts(datetime!(2030-03-01 15:45 +2))
    );
    assert_eq!(
        at("You've hit your session limit · resets 9am"),
        ts(datetime!(2030-03-02 09:00 +2)),
        "that time of day has passed: tomorrow"
    );
    assert_eq!(
        at("You've hit your weekly limit · resets Mon 12:00am"),
        ts(datetime!(2030-03-04 00:00 +2))
    );
    assert_eq!(
        at("You've hit your session limit · resets 12:30pm (Europe/Warsaw)"),
        ts(datetime!(2030-03-02 12:30 +2))
    );
    for none in [
        "You've hit your session limit",
        "You've hit your session limit · resets soon",
        "You've hit your session limit · resets 13:00pm",
    ] {
        assert_eq!(at(none), None, "{none}");
    }
}

#[test]
fn the_pause_says_the_window_its_use_and_the_local_reset_time() {
    let now = datetime!(2030-03-01 14:00 +2);
    let p = |window, resets: time::OffsetDateTime| Pause {
        window,
        used_percentage: 92.4,
        resets_at: resets.unix_timestamp(),
        until_resumed: false,
    };
    assert_eq!(
        pause_text(&p(WindowKind::FiveHour, datetime!(2030-03-01 16:05 +2)), now),
        "paused for usage limits: 5-hour window 92% used, resumes at 16:05"
    );
    assert_eq!(
        pause_text(&p(WindowKind::Weekly, datetime!(2030-03-04 00:00 +2)), now),
        "paused for usage limits: weekly window 92% used, resumes at 03-04 00:00"
    );
}

#[test]
fn a_session_limit_is_never_waited_for_longer_than_its_window() {
    let now = datetime!(2030-03-01 14:00 +2);
    let at = |window, line: &str| resume_after(window, line, now);
    let session = WindowKind::FiveHour;
    assert_eq!(
        at(session, "You've hit your session limit · resets 3:45pm"),
        datetime!(2030-03-01 15:45 +2).unix_timestamp()
    );
    assert_eq!(
        at(session, "You've hit your session limit · resets 1:45pm"),
        now.unix_timestamp(),
        "an old message: the next 1:45pm is further than a session window, so that reset has passed"
    );
    assert_eq!(
        at(session, "You've hit your session limit"),
        datetime!(2030-03-01 19:00 +2).unix_timestamp(),
        "no time named: the length of the window"
    );
    assert_eq!(
        at(
            WindowKind::Weekly,
            "You've hit your weekly limit · resets Mon 12:00am"
        ),
        datetime!(2030-03-04 00:00 +2).unix_timestamp()
    );
}

#[test]
fn a_reading_just_under_the_maximum_age_counts_and_just_over_it_does_not() {
    let cfg = LimitsCfg::default();
    assert_eq!(cfg.max_reading_age_minutes, 5);
    let seen_ago = |used: f64, age: i64| Reading {
        five_hour: Some(Window {
            used_percentage: used,
            resets_at: LATER,
            observed_at: NOW - age,
            source: Source::Session,
        }),
        seven_day: None,
    };
    let at = |used, age| judge(Some(&seen_ago(used, age)), &cfg, NOW);
    assert_eq!(at(20.0, 299), Brake::Open);
    assert_eq!(at(20.0, 300), Brake::Open, "not older than five minutes");
    assert_eq!(at(20.0, 301), Brake::NoReading);
    // a window at its level stays true until it resets: use only grows within a window
    assert_eq!(at(95.0, 301), paused(WindowKind::FiveHour, 95.0, LATER));
    assert_eq!(at(95.0, 3_000), paused(WindowKind::FiveHour, 95.0, LATER));

    let longer = LimitsCfg {
        max_reading_age_minutes: 10,
        ..LimitsCfg::default()
    };
    assert_eq!(judge(Some(&seen_ago(20.0, 301)), &longer, NOW), Brake::Open);
}

#[test]
fn the_maximum_age_must_be_at_least_a_minute() {
    let c = Config::from_toml("[limits]\nmax_reading_age_minutes = 1\n").unwrap();
    assert_eq!(c.limits.max_reading_age_minutes, 1);
    assert!(Config::from_toml("[limits]\nmax_reading_age_minutes = 0\n").is_err());
    assert!(Config::default_toml().contains("max_reading_age_minutes = 5"));
}

/// A status line input: the session, its total API time and the 5-hour use it last received.
fn run_of(session: &str, api_ms: u64, used: f64, resets_at: i64) -> serde_json::Value {
    json!({
        "session_id": session,
        "cost": { "total_api_duration_ms": api_ms },
        "rate_limits": { "five_hour": { "used_percentage": used, "resets_at": resets_at } }
    })
}

fn five(stored: &Stored) -> (f64, i64, i64) {
    let w = stored.reading.five_hour.unwrap();
    (w.used_percentage, w.resets_at, w.observed_at)
}

#[test]
fn timer_runs_of_an_idle_session_do_not_make_the_reading_younger() {
    let mut s = Stored::default();
    assert!(s.report(&run_of("a", 1_000, 52.0, LATER), NOW));
    // the timer: the same numbers, again and again
    s.report(&run_of("a", 1_000, 52.0, LATER), NOW + 60);
    s.report(&run_of("a", 1_000, 52.0, LATER), NOW + 600);
    assert_eq!(five(&s), (52.0, LATER, NOW));
    assert_eq!(
        judge(Some(&s.reading), &LimitsCfg::default(), NOW + 600),
        Brake::NoReading,
        "with only idle sessions the reading turns unknown"
    );
    // a new response of that session: the total API time grew
    s.report(&run_of("a", 1_400, 52.0, LATER), NOW + 660);
    assert_eq!(five(&s), (52.0, LATER, NOW + 660));
}

#[test]
fn a_counter_that_starts_again_is_a_new_response_too() {
    let mut s = Stored::default();
    s.report(&run_of("a", 9_000, 20.0, LATER), NOW);
    s.report(&run_of("a", 300, 21.0, LATER), NOW + 100);
    assert_eq!(five(&s), (21.0, LATER, NOW + 100));
}

#[test]
fn a_lower_value_of_another_session_does_not_replace_a_higher_one_of_the_same_window() {
    let mut s = Stored::default();
    s.report(&run_of("a", 1_000, 69.0, LATER), NOW);
    s.report(&run_of("b", 500, 52.0, LATER), NOW + 30);
    assert_eq!(five(&s), (69.0, LATER, NOW), "neither the value nor its time");
    // the same value from a newer response confirms it
    s.report(&run_of("b", 900, 69.0, LATER), NOW + 90);
    assert_eq!(five(&s), (69.0, LATER, NOW + 90));
    // an idle session repeating that value later does not undo the newer time
    s.report(&run_of("a", 1_000, 69.0, LATER), NOW + 120);
    assert_eq!(five(&s), (69.0, LATER, NOW + 90));
    s.report(&run_of("b", 1_000, 70.5, LATER), NOW + 150);
    assert_eq!(five(&s), (70.5, LATER, NOW + 150));
}

#[test]
fn a_later_reset_starts_the_new_window_and_an_earlier_one_is_ignored() {
    let mut s = Stored::default();
    s.report(&run_of("a", 1_000, 95.0, LATER), NOW);
    s.report(&run_of("b", 500, 3.0, LATER + 18_000), NOW + 30);
    assert_eq!(five(&s), (3.0, LATER + 18_000, NOW + 30));
    s.report(&run_of("a", 1_500, 96.0, LATER), NOW + 60);
    assert_eq!(five(&s), (3.0, LATER + 18_000, NOW + 30));
}

#[test]
fn an_input_that_cannot_say_whether_a_response_came_counts_as_observed_now() {
    let mut s = Stored::default();
    let bare = json!({ "rate_limits": { "five_hour": { "used_percentage": 5, "resets_at": LATER } } });
    s.report(&bare, NOW);
    s.report(&bare, NOW + 60);
    assert_eq!(five(&s), (5.0, LATER, NOW + 60));
    assert!(s.sessions.is_empty());
    assert!(
        !s.report(&json!({ "session_id": "a" }), NOW),
        "no limits: nothing to keep"
    );
}

#[test]
fn a_session_that_has_not_run_for_a_week_is_forgotten() {
    let mut s = Stored::default();
    s.report(&run_of("old", 1, 5.0, LATER), NOW);
    s.report(&run_of("new", 1, 5.0, LATER), NOW + 8 * 86_400);
    assert_eq!(s.sessions.keys().collect::<Vec<_>>(), ["new"]);
}

#[test]
fn the_file_asf_253_wrote_still_loads_and_sessions_are_added_to_it() {
    let old = r#"{"five_hour":{"used_percentage":42.4,"resets_at":1900003600,"observed_at":1899999995},"seven_day":null}"#;
    let mut s: Stored = serde_json::from_str(old).unwrap();
    assert_eq!(five(&s), (42.4, LATER, NOW - 5));
    assert!(s.sessions.is_empty());
    assert!(!serde_json::to_string(&s).unwrap().contains("sessions"));
    s.report(&run_of("a", 10, 43.0, LATER), NOW);
    let text = serde_json::to_string(&s).unwrap();
    // an asf-253 binary reads the new file as before
    let reading: Reading = serde_json::from_str(&text).unwrap();
    assert_eq!(reading, s.reading);
    assert_eq!(serde_json::from_str::<Stored>(&text).unwrap(), s);
}

#[test]
fn the_countdown_is_given_in_minutes_hours_and_days() {
    for (seconds, says) in [
        (-5, "<1 min"),
        (59, "<1 min"),
        (60, "1 min"),
        (5 * 60 + 59, "5 min"),
        (3_599, "59 min"),
        (3_600, "1 h 00 min"),
        (2 * 3_600 + 5 * 60, "2 h 05 min"),
        (86_399, "23 h 59 min"),
        (86_400, "1 d 00 h"),
        (6 * 86_400 + 8 * 3_600 + 1_800, "6 d 08 h"),
    ] {
        assert_eq!(countdown(seconds), says, "{seconds}");
    }
}

#[test]
fn after_a_reset_the_loop_resumes_by_default_or_waits_and_the_pause_says_which() {
    let default = Config::from_toml("").unwrap();
    assert_eq!(default.limits.after_reset, AfterReset::Resume);
    let wait = Config::from_toml("[limits]\nafter_reset = \"wait\"\n").unwrap();
    assert_eq!(wait.limits.after_reset, AfterReset::Wait);
    assert!(Config::from_toml("[limits]\nafter_reset = \"later\"\n").is_err());
    assert!(Config::default_toml().contains("after_reset = \"resume\""));

    let now = datetime!(2030-03-01 14:00 +2);
    let p = Pause {
        window: WindowKind::FiveHour,
        used_percentage: 93.0,
        resets_at: datetime!(2030-03-01 19:10 +2).unix_timestamp(),
        until_resumed: true,
    };
    assert_eq!(
        pause_text(&p, now),
        "paused for usage limits until you resume (5-hour window 93% used)"
    );
}

// ---- the headless `/usage` text (asf-267); every value is invented ----

const ASKED: i64 = datetime!(2030-01-07 14:00 UTC).unix_timestamp();
const SESSION_RESET: i64 = datetime!(2030-01-07 18:20 UTC).unix_timestamp();
const WEEK_RESET: i64 = datetime!(2030-01-12 00:00 UTC).unix_timestamp();

const SESSION_LINE: &str = "Current session: 41% used · 23m of 5h · resets Jan 7, 6:20pm (UTC)";
const WEEK_LINE: &str = "Current week (all models): 63% used · day 2 of 7 · resets Jan 12, 12am (UTC)";

fn screen(session: &str, week: &str) -> String {
    format!(
        "You are currently using your subscription to power your Claude Code usage\n\n\
         {session}\n{week}\n\nWhat's contributing to your usage?\n\nLast 24h · 12 requests · 1 sessions\n  \
         50%  Compact before you step away · run /compact\n"
    )
}

fn probed(used: f64, resets_at: i64) -> Window {
    Window {
        used_percentage: used,
        resets_at,
        observed_at: ASKED,
        source: Source::Probe,
    }
}

#[test]
fn the_usage_text_gives_both_windows_with_their_reset_instants() {
    let expected = Reading {
        five_hour: Some(probed(41.0, SESSION_RESET)),
        seven_day: Some(probed(63.0, WEEK_RESET)),
    };
    assert_eq!(
        parse_usage(&screen(SESSION_LINE, WEEK_LINE), ASKED),
        Some(expected.clone())
    );
    // the shape of an older version, without the part of the window that has passed, and CRLF endings
    let short = screen(
        "Current session: 41% used · resets Jan 7, 6:20pm (UTC)",
        "Current week (all models): 63% used · resets Jan 12, 12am (UTC)",
    )
    .replace('\n', "\r\n");
    assert_eq!(parse_usage(&short, ASKED), Some(expected));
}

#[test]
fn a_reset_in_the_next_year_and_a_fraction_of_a_percent_are_read() {
    let now = datetime!(2030-12-30 22:00 UTC).unix_timestamp();
    let text = screen(
        "Current session: 0% used · resets Dec 31, 2:05am (UTC)",
        "Current week (all models): 7.5% used · resets Jan 2, 3pm (UTC)",
    );
    let r = parse_usage(&text, now).unwrap();
    let five = r.five_hour.unwrap();
    let week = r.seven_day.unwrap();
    assert_eq!(
        (five.used_percentage, five.resets_at),
        (0.0, datetime!(2030-12-31 02:05 UTC).unix_timestamp())
    );
    assert_eq!(
        (week.used_percentage, week.resets_at),
        (7.5, datetime!(2031-01-02 15:00 UTC).unix_timestamp())
    );
}

#[test]
fn anything_unexpected_in_the_usage_text_gives_no_reading() {
    let cases: &[(&str, &str)] = &[
        // a line missing
        (SESSION_LINE, ""),
        ("", WEEK_LINE),
        // changed wording
        (
            "Current session: 41% consumed · resets Jan 7, 6:20pm (UTC)",
            WEEK_LINE,
        ),
        ("Current session: 41% used", WEEK_LINE),
        (
            "Current session: 41% used · renews Jan 7, 6:20pm (UTC)",
            WEEK_LINE,
        ),
        (
            "Current session: 41% used · extra · resets Jan 7, 6:20pm (UTC)",
            WEEK_LINE,
        ),
        (
            "Current session: many% used · resets Jan 7, 6:20pm (UTC)",
            WEEK_LINE,
        ),
        (
            "Current session: -1% used · resets Jan 7, 6:20pm (UTC)",
            WEEK_LINE,
        ),
        // other date formats
        ("Current session: 41% used · resets 6:20pm (UTC)", WEEK_LINE),
        ("Current session: 41% used · resets 07/01 18:20 (UTC)", WEEK_LINE),
        ("Current session: 41% used · resets Monday 6pm (UTC)", WEEK_LINE),
        ("Current session: 41% used · resets Jan 7, 18:20 (UTC)", WEEK_LINE),
        ("Current session: 41% used · resets Feb 30, 6pm (UTC)", WEEK_LINE),
        // a time zone the probe did not ask for: its offset is not known here
        (
            "Current session: 41% used · resets Jan 7, 6:20pm (Europe/Warsaw)",
            WEEK_LINE,
        ),
        ("Current session: 41% used · resets Jan 7, 6:20pm", WEEK_LINE),
        // a reset that no window of this length can have
        (
            "Current session: 41% used · resets Jan 9, 6:20pm (UTC)",
            WEEK_LINE,
        ),
        (
            "Current session: 41% used · resets Jan 6, 6:20pm (UTC)",
            WEEK_LINE,
        ),
        (
            SESSION_LINE,
            "Current week (all models): 63% used · resets Feb 2, 12am (UTC)",
        ),
    ];
    for (session, week) in cases {
        assert_eq!(
            parse_usage(&screen(session, week), ASKED),
            None,
            "{session} / {week}"
        );
    }
    let twice = screen(&format!("{SESSION_LINE}\n{SESSION_LINE}"), WEEK_LINE);
    assert_eq!(parse_usage(&twice, ASKED), None);
    assert_eq!(parse_usage("", ASKED), None);
}

#[test]
fn a_probe_reading_of_a_window_already_stored_is_the_same_window() {
    // the status line gives the reset to the second and the use with decimals
    let earlier = |used, resets_at| Window {
        observed_at: ASKED - 600,
        ..window(used, resets_at)
    };
    let stored = Reading {
        five_hour: Some(earlier(41.6, SESSION_RESET + 40)),
        seven_day: Some(earlier(60.0, WEEK_RESET)),
    };
    let probe = Reading {
        five_hour: Some(probed(41.0, SESSION_RESET)),
        seven_day: Some(probed(63.0, WEEK_RESET - 3_600)),
    };
    let merged = stored.clone().updated(probe.aligned_to(&stored));
    let five = merged.five_hour.unwrap();
    // confirmed: the stored numbers, dated and sourced by the probe
    assert_eq!(
        (
            five.used_percentage,
            five.resets_at,
            five.observed_at,
            five.source
        ),
        (41.6, SESSION_RESET + 40, ASKED, Source::Probe)
    );
    // an hour apart is another window: the rules for two readings apply, the later reset wins
    assert_eq!(merged.seven_day, stored.seven_day);
}

#[test]
fn the_brake_is_blind_while_a_window_it_watches_has_no_counted_reading() {
    let cfg = LimitsCfg::default();
    assert!(blind(None, &cfg, NOW));
    assert!(blind(Some(&reading(Some(10.0), None)), &cfg, NOW));
    assert!(!blind(Some(&reading(Some(10.0), Some(10.0))), &cfg, NOW));
    let old = NOW + 3_000;
    assert!(blind(Some(&reading(Some(10.0), Some(10.0))), &cfg, old));
    let weekly_only = LimitsCfg {
        five_hour_reserve_pct: 0,
        ..LimitsCfg::default()
    };
    assert!(!blind(Some(&reading(None, Some(10.0))), &weekly_only, NOW));
    let off = LimitsCfg {
        weekly_reserve_pct: 0,
        ..weekly_only
    };
    assert!(!blind(None, &off, NOW));
}

#[test]
fn a_probe_is_due_once_per_interval() {
    assert!(probe_due(None, 5, NOW));
    assert!(!probe_due(Some(NOW - 299), 5, NOW));
    assert!(probe_due(Some(NOW - 300), 5, NOW));
    // a clock that went back must not silence the probe
    assert!(probe_due(Some(NOW + 3_600), 5, NOW));
    // 0 turns the probe off
    assert!(!probe_due(None, 0, NOW));
    assert_eq!(LimitsCfg::default().probe_interval_minutes, 5);
}
