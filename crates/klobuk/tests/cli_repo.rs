mod common;

use std::path::Path;

use assert_cmd::prelude::*;
use common::Repo;
use predicates::prelude::*;

#[test]
fn init_creates_factory_config_db_and_ignore_lines() {
    let r = Repo::new();
    let res = r.ok(&["repo", "init", "--prefix", "law"]);
    assert_eq!(res["prefix"], "law");
    assert_eq!(res["created"], true);
    assert!(r.path().join(".factory/config.toml").exists());
    assert!(r.path().join(".factory/factory.db").exists());
    let cfg = std::fs::read_to_string(r.path().join(".factory/config.toml")).unwrap();
    assert!(cfg.contains("prefix = \"law\""), "{cfg}");
    assert!(!cfg.starts_with('\u{feff}'));
    assert!(!cfg.contains('\r'));
    // a fresh repository plans out of the box: the first planning step must fit the budget
    let planner = cfg.split("[planner]").nth(1).expect("template has [planner]");
    assert!(planner.contains("\nbudget_usd = 5.0 "), "{planner}");
    for f in [".gitignore", ".git/info/exclude"] {
        let s = std::fs::read_to_string(r.path().join(f)).unwrap();
        for line in [
            ".factory/factory.db",
            ".factory/factory.db-wal",
            ".factory/runs/",
            ".factory/plan/",
            ".worktrees/",
            "CLAUDE.local.md",
        ] {
            assert!(s.lines().any(|l| l == line), "{f} missing {line}:\n{s}");
        }
    }
}

#[test]
fn init_is_idempotent_on_gitignore_and_on_a_second_run() {
    let r = Repo::new();
    std::fs::write(r.path().join(".gitignore"), "target/\n.worktrees/\n").unwrap();
    r.ok(&["repo", "init"]);
    let s = std::fs::read_to_string(r.path().join(".gitignore")).unwrap();
    assert_eq!(s.lines().filter(|l| *l == ".worktrees/").count(), 1);
    assert!(s.starts_with("target/\n"));
    let res = r.ok(&["repo", "init"]);
    assert_eq!(res["created"], false, "{res}");
    assert_eq!(res["prefix"], "kb", "{res}");
}

/// An existing repo (older `init`, no plan line) gets `.factory/plan/` exactly once per file,
/// and a second run leaves both files byte-for-byte unchanged.
#[test]
fn init_adds_the_plan_dir_once_and_a_second_run_changes_nothing() {
    let r = Repo::new();
    std::fs::write(r.path().join(".gitignore"), "target/\n.factory/runs/\n").unwrap();
    r.ok(&["repo", "init"]);
    let read = |f: &str| std::fs::read_to_string(r.path().join(f)).unwrap();
    let (gi, ex) = (read(".gitignore"), read(".git/info/exclude"));
    for (f, s) in [(".gitignore", &gi), (".git/info/exclude", &ex)] {
        assert_eq!(
            s.lines().filter(|l| *l == ".factory/plan/").count(),
            1,
            "{f}:\n{s}"
        );
    }
    r.ok(&["repo", "init"]);
    assert_eq!(read(".gitignore"), gi, ".gitignore changed on a second run");
    assert_eq!(read(".git/info/exclude"), ex, "exclude changed on a second run");
}

/// A clone brings the committed `.factory/config.toml` but no database: init adopts the config.
#[test]
fn init_adopts_a_committed_config_and_creates_the_database() {
    let r = Repo::new();
    r.ok(&["repo", "init", "--prefix", "law"]);
    let cfg_path = r.path().join(".factory/config.toml");
    let before = std::fs::read_to_string(&cfg_path).unwrap();
    for f in ["factory.db", "factory.db-wal", "factory.db-shm"] {
        let _ = std::fs::remove_file(r.path().join(".factory").join(f));
    }
    let (code, ecode, _) = r.err(&["repo", "doctor"]);
    assert_eq!(
        (code, ecode.as_str()),
        (1, "validation"),
        "doctor must flag the missing database"
    );

    let res = r.ok(&["repo", "init"]);
    assert_eq!(res["created"], true, "{res}");
    assert_eq!(
        res["prefix"], "law",
        "prefix comes from the committed config: {res}"
    );
    assert_eq!(
        std::fs::read_to_string(&cfg_path).unwrap(),
        before,
        "config untouched"
    );
    assert_eq!(r.ok(&["issue", "create", "--title", "x"])["id"], "law-1");
    r.ok(&["repo", "doctor"]);

    let (code, ecode, msg) = r.err(&["repo", "init", "--prefix", "other"]);
    assert_eq!((code, ecode.as_str()), (1, "validation"), "{msg}");
    assert!(msg.contains("law"), "{msg}");
}

#[test]
fn init_rejects_bad_prefix_as_usage() {
    let r = Repo::new();
    let (code, ecode, msg) = r.err(&["repo", "init", "--prefix", "Bad"]);
    assert_eq!(code, 1);
    assert_eq!(ecode, "validation");
    assert!(msg.contains("prefix"));
    assert!(
        !r.path().join(".factory").exists(),
        "nothing written on validation failure"
    );
}

#[test]
fn status_json_envelope() {
    let r = Repo::initialised();
    let res = r.ok(&["repo", "status"]);
    assert_eq!(res["prefix"], "asf");
    assert_eq!(res["next_seq"], 1);
    assert_eq!(res["counts"]["backlog"], 0);
    assert_eq!(res["claims"], 0);
    assert_eq!(res["lane"], "orchestrator");
    assert!(res["root"].as_str().unwrap().len() > 3);
}

#[test]
fn status_human_output_is_text() {
    let r = Repo::initialised();
    r.klobuk()
        .args(["repo", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("prefix: asf").and(predicate::str::contains("{\"ok\"").not()));
}

#[test]
fn status_shows_the_latest_usage_reading_and_its_age() {
    let r = Repo::initialised();
    let user = tempfile::tempdir().unwrap();
    let private = user.path().join("private.toml");
    let status = |json: bool| {
        let mut c = r.klobuk_private(&private);
        c.args(["repo", "status"]);
        if json {
            c.arg("--json");
        }
        let out = c.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert!(
        status(false).contains("usage limits: no reading"),
        "{}",
        status(false)
    );

    // invented numbers: one window ahead of its reset, one past it, both read two minutes ago
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let seen = now - 120;
    std::fs::write(
        user.path().join("limits.json"),
        format!(
            r#"{{"five_hour":{{"used_percentage":42.4,"resets_at":{},"observed_at":{seen}}},
                "seven_day":{{"used_percentage":77,"resets_at":{},"observed_at":{seen}}}}}"#,
            now + 3600,
            now - 60
        ),
    )
    .unwrap();
    let text = status(false);
    assert!(
        text.contains("usage limits: 5-hour window 42% used, resets "),
        "{text}"
    );
    assert!(
        text.contains("5-hour window 42% used, resets in 59 min, at ")
            || text.contains("5-hour window 42% used, resets in 1 h 00 min, at "),
        "{text}"
    );
    assert!(
        text.contains(
            "(read 2 min ago by a session); weekly window 77% used, reset since (read 2 min ago by a session)"
        ),
        "{text}"
    );
    let v: serde_json::Value = serde_json::from_str(status(true).trim()).unwrap();
    let five = &v["result"]["limits"]["five_hour"];
    assert_eq!(five["used_percentage"], 42.4, "{v}");
    assert_eq!(five["resets_at"], now + 3600, "{v}");
    assert!(five["age_s"].as_i64().unwrap() >= 120, "{v}");
    assert_eq!(v["result"]["limits"]["seven_day"]["reset_passed"], true, "{v}");
    assert_eq!(v["result"]["limits"]["five_hour"]["known"], true, "{v}");

    // the same file six minutes on: older than the maximum age of five
    std::fs::write(
        user.path().join("limits.json"),
        format!(
            r#"{{"five_hour":{{"used_percentage":42.4,"resets_at":{},"observed_at":{}}}}}"#,
            now + 3600,
            now - 360
        ),
    )
    .unwrap();
    let text = status(false);
    assert!(
        text.contains("usage limits: unknown (last reading 6 min old); 5-hour window 42% used"),
        "{text}"
    );
}

#[test]
fn not_initialised_is_not_found_exit_1() {
    let r = Repo::new();
    let (code, ecode, msg) = r.err(&["repo", "status"]);
    assert_eq!(code, 1);
    assert_eq!(ecode, "not_found");
    assert!(msg.contains("klobuk repo init"), "{msg}");
}

#[test]
fn outside_git_repo_is_not_found() {
    let r = Repo::new();
    let plain = tempfile::tempdir().unwrap();
    let (v, code) = r.json_in(plain.path(), &["repo", "status"]);
    assert_eq!(code, 1);
    assert_eq!(v["error"]["code"], "not_found");
}

#[test]
fn locate_from_worktree_and_repo_flag() {
    let r = Repo::initialised();
    let wt = r.worktree("asf-9");
    let from_wt = r.json_in(&wt, &["repo", "status"]).0;
    let from_root = r.json(&["repo", "status"]).0;
    // the roots are full paths: compare them without printing them
    assert!(
        from_wt["result"]["root"] == from_root["result"]["root"],
        "the worktree reports another root"
    );
    assert_eq!(
        from_wt["result"]["lane"], "asf-9",
        "lane resolved from worktree cwd"
    );

    let elsewhere = tempfile::tempdir().unwrap();
    let root = r.path().to_str().unwrap().to_string();
    let via_flag = r
        .json_in(elsewhere.path(), &["--repo", &root, "repo", "status"])
        .0;
    assert!(
        via_flag["result"]["root"] == from_root["result"]["root"],
        "`--repo` reports another root"
    );
}

#[test]
fn lane_flag_and_env() {
    let r = Repo::initialised();
    assert_eq!(r.ok(&["--lane", "asf-3", "repo", "status"])["lane"], "asf-3");
    let out = r
        .klobuk()
        .env("KLOBUK_ISSUE", "asf-4")
        .args(["repo", "status", "--json"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["result"]["lane"], "asf-4");
}

#[test]
fn usage_error_exit_2_and_help_exit_0() {
    let r = Repo::initialised();
    r.klobuk().args(["repo", "bogus"]).assert().code(2);
    r.klobuk()
        .args(["--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("klobuk"));
    r.klobuk().args(["repo", "init", "--prefix"]).assert().code(2);
}

/// Repo whose `[merge] target` is `github`, with an `origin` remote when `with_remote`.
fn github_target_repo(with_remote: bool) -> Repo {
    let r = Repo::initialised();
    let cfg = r.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("target = \"local\"", "target = \"github\"");
    std::fs::write(&cfg, s).unwrap();
    if with_remote {
        common::git(
            r.path(),
            &["remote", "add", "origin", "https://example.test/acme/widgets.git"],
        );
    }
    r
}

/// `klobuk repo doctor --json` with `git` standing in for `gh` (`KLOBUK_GH_BIN=git`). With `logged_in`,
/// a git alias makes `git auth status` succeed and print a line like `gh auth status` does;
/// without it `git auth status` fails ("not a git command"), like an unauthenticated `gh`.
fn doctor_with_fake_gh(r: &Repo, logged_in: bool) -> (serde_json::Value, i32) {
    let mut c = r.klobuk();
    c.env("KLOBUK_GH_BIN", "git");
    if logged_in {
        c.env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "alias.auth")
            .env("GIT_CONFIG_VALUE_0", "!echo Logged in to github.com as tester");
    }
    let out = c.args(["repo", "doctor", "--json"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("not json: {e}\n{stdout}"));
    (v, out.status.code().unwrap_or(-1))
}

fn check<'a>(report: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no `{name}` check in {report}"))
}

#[test]
fn doctor_github_target_passes_with_authenticated_gh_and_a_remote() {
    let r = github_target_repo(true);
    let (v, code) = doctor_with_fake_gh(&r, true);
    assert_eq!((code, &v["ok"]), (0, &serde_json::Value::Bool(true)), "{v}");
    let gh = check(&v["result"], "github");
    assert_eq!(gh["ok"], true, "{gh}");
    assert_eq!(gh["required"], true, "{gh}");
    let detail = gh["detail"].as_str().unwrap();
    assert!(detail.contains("Logged in to github.com as tester"), "{detail}");
    assert!(
        detail.contains("https://example.test/acme/widgets.git"),
        "{detail}"
    );
}

#[test]
fn doctor_github_target_fails_when_gh_auth_status_fails() {
    let r = github_target_repo(true);
    let (v, code) = doctor_with_fake_gh(&r, false);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["error"]["code"], "validation", "{v}");
    let msg = v["error"]["message"].as_str().unwrap();
    assert!(msg.contains("github"), "{msg}");
}

#[test]
fn doctor_github_target_fails_when_the_remote_does_not_resolve() {
    let r = github_target_repo(false);
    let (v, code) = doctor_with_fake_gh(&r, true);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["error"]["code"], "validation", "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("github"), "{v}");
}

#[test]
fn doctor_local_target_skips_the_github_check_and_never_fails() {
    let r = Repo::initialised();
    // gh is not even looked up for the local target
    let out = r
        .klobuk()
        .env("KLOBUK_GH_BIN", "klobuk-no-such-gh-binary")
        .args(["repo", "doctor", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["result"]["ok"], true, "{v}");
    let gh = check(&v["result"], "github");
    assert_eq!(gh["ok"], false, "{gh}");
    assert_eq!(gh["required"], false, "{gh}");
    assert!(gh["detail"].as_str().unwrap().contains("local"), "{gh}");
}

/// `repo doctor --json` result for a local-target repo; asserts the exit code is 0 (never `fail`).
fn doctor_gitignore(r: &Repo) -> serde_json::Value {
    let out = r.klobuk().args(["repo", "doctor", "--json"]).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["result"]["ok"], true, "{v}");
    check(&v["result"], "gitignore").clone()
}

#[test]
fn doctor_gitignore_is_ok_after_init() {
    let r = Repo::new();
    r.ok(&["repo", "init", "--prefix", "asf"]);
    let c = doctor_gitignore(&r);
    assert_eq!(c["ok"], true, "{c}");
    assert_eq!(c["required"], false, "{c}");
}

#[test]
fn doctor_gitignore_accepts_lines_split_across_gitignore_and_exclude() {
    let r = Repo::new();
    r.ok(&["repo", "init", "--prefix", "asf"]);
    let drop_plan = |f: &str| {
        let p = r.path().join(f);
        let s = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, s.replace(".factory/plan/\n", "")).unwrap();
    };
    // gone from .gitignore only: still ignored through .git/info/exclude
    drop_plan(".gitignore");
    assert_eq!(doctor_gitignore(&r)["ok"], true);
    // gone from both: warn, never fail
    drop_plan(".git/info/exclude");
    let c = doctor_gitignore(&r);
    assert_eq!(c["ok"], false, "{c}");
    assert_eq!(c["required"], false, "{c}");
    let d = c["detail"].as_str().unwrap();
    assert!(d.contains(".factory/plan/"), "{d}");
    assert!(d.contains("run `klobuk repo init` to add them"), "{d}");
    assert!(!d.contains(".worktrees/"), "only missing lines are listed: {d}");
    // init repairs it
    r.ok(&["repo", "init"]);
    assert_eq!(doctor_gitignore(&r)["ok"], true);
}

#[test]
fn doctor_gitignore_warns_when_neither_file_exists() {
    let r = Repo::initialised();
    std::fs::remove_file(r.path().join(".gitignore")).unwrap();
    std::fs::remove_file(r.path().join(".git/info/exclude")).unwrap();
    let c = doctor_gitignore(&r);
    assert_eq!(c["ok"], false, "{c}");
    assert_eq!(c["required"], false, "{c}");
    let d = c["detail"].as_str().unwrap();
    assert!(d.contains("neither"), "{d}");
    assert!(d.contains(".factory/plan/") && d.contains(".worktrees/"), "{d}");
}

fn write_pulse(r: &Repo, pid: u32, last_tick_at: &str, stop_reason: Option<&str>) {
    let dir = r.path().join(".factory/runs");
    std::fs::create_dir_all(&dir).unwrap();
    let pulse = serde_json::json!({
        "pid": pid, "started_at": last_tick_at, "last_tick_at": last_tick_at,
        "mode": "dispatch", "interval_s": 10, "max_ticks": 633, "ticks": 633,
        "stopped_at": stop_reason.map(|_| last_tick_at), "stop_reason": stop_reason,
    });
    std::fs::write(dir.join("serve.json"), pulse.to_string()).unwrap();
}

fn doctor_loop(r: &Repo) -> serde_json::Value {
    let out = r.klobuk().args(["repo", "doctor", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "the loop never fails doctor");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    check(&v["result"], "loop").clone()
}

#[test]
fn doctor_says_whether_keep_awake_is_on_and_where_it_works() {
    let r = Repo::initialised();
    for on in [false, true] {
        let value = on.to_string();
        r.klobuk()
            .args(["config", "set", "serve.keep_awake", &value])
            .assert()
            .success();
        let out = r.klobuk().args(["repo", "doctor", "--json"]).output().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let c = check(&v["result"], "keep_awake").clone();
        assert_eq!(
            (c["ok"].clone(), c["required"].clone()),
            (true.into(), false.into()),
            "{c}"
        );
        let d = c["detail"].as_str().unwrap();
        assert!(d.starts_with(if on { "on" } else { "off" }), "{d}");
        assert_eq!(d.contains("does nothing on this system"), !cfg!(windows), "{d}");
    }
}

#[test]
fn doctor_says_what_the_battery_floor_is_and_that_it_works_on_windows_only() {
    let r = Repo::initialised();
    for floor in ["0", "30"] {
        r.klobuk()
            .args(["config", "set", "serve.min_battery_percent", floor])
            .assert()
            .success();
        let out = r.klobuk().args(["repo", "doctor", "--json"]).output().unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let c = check(&v["result"], "min_battery").clone();
        assert_eq!(
            (c["ok"].clone(), c["required"].clone()),
            (true.into(), false.into()),
            "{c}"
        );
        let d = c["detail"].as_str().unwrap();
        assert!(d.starts_with(if floor == "0" { "off" } else { "30%" }), "{d}");
        assert!(d.contains("Windows"), "{d}");
        assert_eq!(d.contains("does nothing on this system"), !cfg!(windows), "{d}");
    }
}

#[test]
fn doctor_reports_a_loop_that_never_ran() {
    let r = Repo::initialised();
    let c = doctor_loop(&r);
    assert_eq!(
        (c["ok"].clone(), c["required"].clone()),
        (false.into(), false.into()),
        "{c}"
    );
    assert_eq!(
        c["detail"], "the loop is not running — start it: klobuk serve --dispatch",
        "{c}"
    );
}

#[test]
fn doctor_reports_a_live_loop_as_ok_and_names_its_pid() {
    let r = Repo::initialised();
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    write_pulse(&r, std::process::id(), &now, None); // this test process is alive
    let c = doctor_loop(&r);
    assert_eq!(c["ok"], true, "{c}");
    let d = c["detail"].as_str().unwrap();
    assert!(
        d.contains("running (dispatch)") && d.contains(&format!("pid {}", std::process::id())),
        "{d}"
    );
}

#[test]
fn doctor_reports_a_stopped_loop_with_the_reason_and_the_same_words_as_the_tui() {
    let r = Repo::initialised();
    write_pulse(&r, 1, "2020-01-01T00:00:00Z", Some("max_ticks"));
    let c = doctor_loop(&r);
    assert_eq!(c["ok"], false, "{c}");
    let d = c["detail"].as_str().unwrap();
    assert!(
        d.starts_with("the loop stopped ")
            && d.ends_with(" ago: max_ticks (633) — start it again: klobuk serve --dispatch"),
        "{d}"
    );
    // and in the human output
    let out = r.klobuk().args(["repo", "doctor"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("warn loop") && text.contains("max_ticks (633)"),
        "{text}"
    );
}

#[test]
fn doctor_treats_a_stale_pulse_without_a_stop_as_stopped_without_a_reason() {
    let r = Repo::initialised();
    write_pulse(&r, std::process::id(), "2020-01-01T00:00:00Z", None);
    let c = doctor_loop(&r);
    assert_eq!(c["ok"], false, "{c}");
    assert!(c["detail"].as_str().unwrap().contains("without a reason"), "{c}");
}

#[test]
fn json_usage_error_is_still_an_envelope() {
    let r = Repo::initialised();
    let out = r.klobuk().args(["--json", "repo", "bogus"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "usage");
}

/// A new repository numbers its issues `kb-N`; a repository whose committed config says `asf`
/// keeps that prefix (nothing is migrated).
#[test]
fn a_new_repository_defaults_to_kb_and_a_config_that_says_asf_keeps_asf() {
    let fresh = Repo::new();
    assert_eq!(fresh.ok(&["repo", "init"])["prefix"], "kb");
    assert_eq!(fresh.ok(&["issue", "create", "--title", "x"])["id"], "kb-1");

    let old = Repo::new();
    old.ok(&["repo", "init", "--prefix", "asf"]);
    for f in ["factory.db", "factory.db-wal", "factory.db-shm"] {
        let _ = std::fs::remove_file(old.path().join(".factory").join(f));
    }
    let res = old.ok(&["repo", "init"]);
    assert_eq!(
        res["prefix"], "asf",
        "prefix comes from the committed config: {res}"
    );
    assert_eq!(old.ok(&["issue", "create", "--title", "x"])["id"], "asf-1");
    old.ok(&["repo", "doctor"]);
}

// ---- doctor and the private file (asf-236); the words and the account name are invented ----

/// `repo doctor --json` with the private file at `file` (or none): the exit code, the `private` check
/// and the whole output, so a test can prove that no entry was printed.
fn doctor_private(r: &Repo, file: Option<&std::path::Path>) -> (Option<i32>, serde_json::Value, String) {
    let mut c = r.klobuk();
    if let Some(f) = file {
        c.env(common::ENV_PRIVATE_FILE, f);
    }
    let out = c.args(["repo", "doctor", "--json"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
    let private = check(&v["result"], "private").clone();
    (out.status.code(), private, text)
}

fn private_in_tempdir(text: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::Builder::new()
        .prefix("klobuk-private-")
        .tempdir()
        .unwrap();
    let file = dir.path().join("private.toml");
    std::fs::write(&file, text).unwrap();
    (dir, file)
}

#[test]
fn doctor_says_there_is_no_private_file_when_there_is_none() {
    let r = Repo::initialised();
    let (code, c, _) = doctor_private(&r, None);
    assert_eq!(code, Some(0));
    assert_eq!(
        (c["ok"].as_bool(), c["required"].as_bool()),
        (Some(true), Some(false)),
        "{c}"
    );
    let d = c["detail"].as_str().unwrap();
    assert!(
        d.contains("no private file at") && d.contains("no-private-file.toml"),
        "the detail does not say that the private file is absent"
    );
    assert!(
        d.contains("account name not watched"),
        "no account in the test environment: {d}"
    );
}

#[test]
fn doctor_reports_the_private_file_path_and_counts_but_never_an_entry() {
    let r = Repo::initialised();
    let (_dir, file) =
        private_in_tempdir("watch = [\"zedwick\", \"quillan\"]\nallow_emails = [\"zed@corp.example\"]\n");
    let (code, c, text) = doctor_private(&r, Some(&file));
    assert_eq!(code, Some(0));
    assert_eq!(c["ok"], true, "{c}");
    let d = c["detail"].as_str().unwrap();
    let path = file.to_string_lossy().replace('\\', "/");
    assert!(
        d.starts_with(&path),
        "the path of the private file does not come first"
    );
    assert!(
        d.contains("2 watched word(s)") && d.contains("1 allowed e-mail entr"),
        "{d}"
    );
    for entry in ["zedwick", "quillan", "zed@corp", "corp.example"] {
        assert!(!text.contains(entry), "{entry} printed: {text}");
    }
    // the human output has the same line
    let out = r.klobuk_private(&file).args(["repo", "doctor"]).output().unwrap();
    let human = String::from_utf8_lossy(&out.stdout);
    assert!(
        human.contains("2 watched word(s)") && !human.contains("zedwick"),
        "{human}"
    );
}

#[test]
fn doctor_says_whether_the_account_name_is_watched() {
    let r = Repo::initialised();
    for (name, word) in [
        ("kimball", "account name watched"),
        ("jo", "account name not watched"),
    ] {
        let out = r
            .klobuk()
            .env("USERNAME", name)
            .args(["repo", "doctor", "--json"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let v: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        let d = check(&v["result"], "private")["detail"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(d.contains(word), "{d}");
        if name.len() > 3 {
            // (a two-letter name could occur in the random temp path)
            assert!(!text.contains(name), "the account name is never printed: {text}");
        }
    }
}

#[test]
fn doctor_warns_when_the_private_file_lies_inside_a_git_work_tree() {
    let r = Repo::initialised();
    let inside = r.path().join("private.toml");
    std::fs::write(&inside, "watch = [\"zedwick\"]\n").unwrap();
    let (code, c, text) = doctor_private(&r, Some(&inside));
    assert_eq!(code, Some(0), "advisory only: {text}");
    assert_eq!(
        (c["ok"].as_bool(), c["required"].as_bool()),
        (Some(false), Some(false)),
        "{c}"
    );
    let d = c["detail"].as_str().unwrap();
    assert!(
        d.contains("git work tree") && d.contains("must not be kept in a repository"),
        "{d}"
    );
    assert!(
        d.contains("1 watched word(s)") && !text.contains("zedwick"),
        "{text}"
    );

    // outside any repository the same file is fine
    let (_dir, outside) = private_in_tempdir("watch = [\"zedwick\"]\n");
    let (_, c, _) = doctor_private(&r, Some(&outside));
    assert_eq!(c["ok"], true, "{c}");
}

#[test]
fn doctor_flags_an_unreadable_private_file_without_quoting_it() {
    let r = Repo::initialised();
    let (_dir, file) = private_in_tempdir("watch = [zedwick\n");
    let (code, c, text) = doctor_private(&r, Some(&file));
    assert_eq!(code, Some(0), "advisory only: {text}");
    assert_eq!(
        (c["ok"].as_bool(), c["required"].as_bool()),
        (Some(false), Some(false)),
        "{c}"
    );
    assert!(c["detail"].as_str().unwrap().contains("not valid"), "{c}");
    assert!(!text.contains("zedwick"), "{text}");
}

#[test]
fn repo_status_names_where_the_usage_reading_came_from() {
    let repo = Repo::initialised();
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let window = |used: u32, source: &str| {
        format!(
            r#"{{"used_percentage":{used},"resets_at":{},"observed_at":{now}{source}}}"#,
            now + 3_600
        )
    };
    // the private file of the tests stands in the repository root, and so does the reading
    let reading = format!(
        r#"{{"five_hour":{},"seven_day":{}}}"#,
        window(41, r#","source":"probe""#),
        window(63, "")
    );
    std::fs::write(repo.path().join("limits.json"), reading).unwrap();
    let res = repo.ok(&["repo", "status"]);
    assert_eq!(res["limits"]["five_hour"]["source"], "probe", "{res}");
    assert_eq!(res["limits"]["seven_day"]["source"], "session", "{res}");
    assert!(res["probe_failure"].is_null(), "{res}");
    let out = repo.klobuk().args(["repo", "status"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("ago by the probe"), "{text}");
    assert!(text.contains("ago by a session"), "{text}");

    std::fs::remove_file(repo.path().join("limits.json")).unwrap();
    let failed = format!(r#"{{"attempted_at":{now},"failure":"no answer within 60 s"}}"#);
    std::fs::write(repo.path().join("limits-probe.json"), failed).unwrap();
    let res = repo.ok(&["repo", "status"]);
    assert_eq!(res["probe_failure"], "no answer within 60 s", "{res}");
    let out = repo.klobuk().args(["repo", "status"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("usage limits: no reading (probe failed "), "{text}");
}

// ---- uncommitted tracked files of the main checkout (asf-244) --------------------------------------

fn commit_all(r: &Repo) {
    common::git(r.path(), &["add", "."]);
    common::git(r.path(), &["commit", "-q", "-m", "factory"]);
}

/// An initialised repository on the fake runtime, everything committed.
fn committed_fake_repo() -> Repo {
    let r = Repo::initialised();
    let cfg = r.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("runtime = \"herdr\"", "runtime = \"fake\"");
    std::fs::write(&cfg, s).unwrap();
    commit_all(&r);
    r
}

/// `README.txt` (tracked) changed, plus an untracked and an ignored file that must not warn.
fn dirty_readme(r: &Repo) {
    std::fs::write(r.path().join("README.txt"), "changed\n").unwrap();
    std::fs::write(r.path().join("scratch.txt"), "untracked\n").unwrap();
    let exclude = r.path().join(".git/info/exclude");
    let s = std::fs::read_to_string(&exclude).unwrap();
    std::fs::write(&exclude, format!("{s}*.log\n")).unwrap();
    std::fs::write(r.path().join("noise.log"), "ignored\n").unwrap();
}

fn human(r: &Repo, args: &[&str]) -> (String, String) {
    let out = r.klobuk().args(args).output().unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).replace('\r', "");
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    (text(&out.stdout), text(&out.stderr))
}

#[test]
fn doctor_warns_about_uncommitted_factory_files_and_not_about_the_owners_work() {
    let r = committed_fake_repo();
    assert_eq!(check(&r.ok(&["repo", "doctor"]), "checkout")["ok"], true);

    std::fs::write(r.path().join("README.txt"), "the owner's work\n").unwrap();
    assert_eq!(check(&r.ok(&["repo", "doctor"]), "checkout")["ok"], true);

    r.set_config("scheduler.max_parallel", "4");
    let report = r.ok(&["repo", "doctor"]);
    let found = check(&report, "checkout");
    assert_eq!(
        (&found["ok"], &found["required"]),
        (&serde_json::json!(false), &serde_json::json!(false)),
        "a warning, never a failure: {found}"
    );
    let detail = found["detail"].as_str().unwrap();
    for part in [
        "will not be merged",
        "git add .factory/config.toml",
        "git commit -m \"chore: commit local changes\" -- .factory/config.toml",
    ] {
        assert!(detail.contains(part), "{part:?} missing in {detail}");
    }
    assert!(
        !detail.contains("README.txt") && !detail.contains("&&"),
        "{detail}"
    );
}

#[test]
fn the_issue_export_warns_only_when_an_open_scope_names_it() {
    let r = committed_fake_repo();
    let export = r.path().join(".factory/issues.jsonl");
    std::fs::write(&export, "{}\n").unwrap();
    commit_all(&r);
    r.create_issue("code", &["--scope", "src/**"]);
    std::fs::write(&export, "{\"n\":1}\n").unwrap();
    assert_eq!(check(&r.ok(&["repo", "doctor"]), "checkout")["ok"], true);

    r.create_issue("factory data", &["--scope", ".factory/**"]);
    let report = r.ok(&["repo", "doctor"]);
    let found = check(&report, "checkout");
    assert_eq!(found["ok"], false, "{found}");
    assert!(found["detail"]
        .as_str()
        .unwrap()
        .contains(".factory/issues.jsonl"));
}

#[test]
fn run_start_names_the_task_whose_scope_holds_an_uncommitted_file() {
    let r = committed_fake_repo();
    let id = r.create_issue("docs", &["--ready", "--scope", "README.txt"]);
    dirty_readme(&r);

    let res = r.ok(&["run", "start", &id]);
    assert_eq!(res["run"]["issue_id"], id.as_str(), "it warns and starts: {res}");
    assert_eq!(
        res["uncommitted"]["files"],
        serde_json::json!(["README.txt"]),
        "untracked and ignored files do not warn: {res}"
    );
    assert_eq!(res["blocked_merges"][0]["issue"], id.as_str(), "{res}");
    assert_eq!(
        res["blocked_merges"][0]["files"],
        serde_json::json!(["README.txt"]),
        "{res}"
    );
}

#[test]
fn run_start_with_a_scope_that_misses_the_file_warns_without_naming_the_task() {
    let r = committed_fake_repo();
    let id = r.create_issue("code", &["--ready", "--scope", "src/**"]);
    dirty_readme(&r);

    let (out, text) = human(&r, &["run", "start", &id]);
    assert!(!out.contains("WARNING"), "said once, before the start: {out}");
    for part in [
        "WARNING",
        "README.txt",
        "No branch will be merged",
        "git add README.txt",
        "git commit -m \"chore: commit local changes\" -- README.txt",
    ] {
        assert!(text.contains(part), "{part:?} missing in {text}");
    }
    assert!(!text.contains("its file scope"), "{text}");
    assert!(!text.contains("&&") && !text.contains("noise.log"), "{text}");
}

#[test]
fn run_start_in_a_clean_checkout_says_nothing_about_it() {
    let r = committed_fake_repo();
    let id = r.create_issue("code", &["--ready", "--scope", "src/**"]);
    let res = r.ok(&["run", "start", &id]);
    assert_eq!(res["uncommitted"], serde_json::Value::Null, "{res}");
    assert_eq!(res["blocked_merges"], serde_json::json!([]), "{res}");
}

#[test]
fn a_dispatch_names_the_started_task_only_when_its_scope_matches() {
    for (scope, named) in [("README.txt", true), ("src/**", false)] {
        let r = committed_fake_repo();
        let id = r.create_issue("task", &["--ready", "--scope", scope]);
        dirty_readme(&r);

        let res = r.ok(&["serve", "--once", "--dispatch"]);
        assert_eq!(res["started"], serde_json::json!([id]), "{res}");
        assert_eq!(
            res["uncommitted"]["files"],
            serde_json::json!(["README.txt"]),
            "{res}"
        );
        let blocked = res["blocked_merges"].as_array().unwrap();
        assert_eq!(blocked.len(), usize::from(named), "{scope}: {res}");
        if named {
            assert_eq!(blocked[0]["issue"], id.as_str(), "{res}");
            let message = blocked[0]["message"].as_str().unwrap();
            assert!(
                message.contains(&id) && message.contains("README.txt"),
                "{message}"
            );
        }
    }
}

#[test]
fn serve_warns_at_start_up_and_in_its_ticks() {
    let r = committed_fake_repo();
    dirty_readme(&r);

    let (_, err) = human(&r, &["serve", "--until-done"]);
    for part in [
        "WARNING",
        "README.txt",
        "No branch will be merged",
        "git add README.txt",
    ] {
        assert!(err.contains(part), "{part:?} missing in {err}");
    }
    let (out, _) = human(&r, &["serve", "--once"]);
    assert!(out.contains("WARNING") && out.contains("README.txt"), "{out}");
}

/// Runs a command that must fail and returns what it wrote on stderr.
fn failing(r: &Repo, args: &[&str]) -> String {
    let out = r.klobuk().args(args).arg("--json").output().unwrap();
    assert_ne!(out.status.code(), Some(0), "{args:?} was meant to fail");
    String::from_utf8_lossy(&out.stderr).replace('\r', "")
}

#[test]
fn run_start_warns_before_the_start_even_when_the_start_fails() {
    let r = committed_fake_repo();
    let first = r.create_issue("first", &["--ready", "--scope", "src/**"]);
    let blocked = r.create_issue("second", &["--dep", &first, "--scope", "README.txt"]);
    dirty_readme(&r);

    let err = failing(&r, &["run", "start", &blocked]);
    let named = format!("{blocked}: its file scope");
    for part in ["WARNING", named.as_str(), "git add README.txt"] {
        assert!(err.contains(part), "{part:?} missing in {err}");
    }
}

#[test]
fn serve_once_warns_before_the_tick_even_when_the_tick_fails() {
    let r = committed_fake_repo();
    let cfg = r.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg)
        .unwrap()
        // a glob the plan refuses: the config loads, the dispatch of the tick fails
        .replace("hotspots = []", "hotspots = [\"[\"]");
    std::fs::write(&cfg, s).unwrap();

    let err = failing(&r, &["serve", "--once", "--dispatch"]);
    assert!(
        err.contains("WARNING") && err.contains(".factory/config.toml"),
        "{err}"
    );
}

/// A committed repository on the fake runtime that merges through GitHub.
fn committed_github_repo() -> Repo {
    let r = committed_fake_repo();
    let cfg = r.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    assert!(s.contains("target = \"local\""), "{s}");
    std::fs::write(&cfg, s.replace("target = \"local\"", "target = \"github\"")).unwrap();
    commit_all(&r);
    // doctor requires an authenticated `gh` and a remote with this target
    common::git(
        r.path(),
        &["remote", "add", "origin", "https://example.com/sample.git"],
    );
    r
}

#[test]
fn a_github_target_warns_that_the_owners_file_blocks_every_branch() {
    let r = committed_github_repo();
    let id = r.create_issue("code", &["--ready", "--scope", "src/**"]);
    dirty_readme(&r);

    let (_, err) = human(&r, &["run", "start", &id]);
    for part in ["WARNING", "README.txt", "No branch will be merged"] {
        assert!(err.contains(part), "{part:?} missing in {err}");
    }
}

#[test]
fn a_github_target_says_a_factory_file_stops_the_pull_not_the_merge() {
    let r = committed_github_repo();
    let id = r.create_issue("factory", &["--ready", "--scope", ".factory/**"]);
    r.set_config("scheduler.max_parallel", "4");

    let (report, code) = doctor_with_fake_gh(&r, true);
    assert_eq!(code, 0, "{report}");
    let found = check(&report["result"], "checkout");
    assert_eq!(found["ok"], false, "{found}");
    let detail = found["detail"].as_str().unwrap();
    assert!(detail.contains("cannot pull a merged branch"), "{detail}");

    let res = r.ok(&["run", "start", &id]);
    let named = res["blocked_merges"][0]["message"].as_str().unwrap();
    assert!(named.contains("cannot pull its merged branch"), "{named}");
}

// ---- gate programs that are not installed (asf-261) -------------------------------------------------

/// The `gates` check of `repo doctor` for a repository with `gates` appended to its config.
fn doctor_gates(gates: &str) -> serde_json::Value {
    doctor_gates_with(gates, &[])
}

/// The same with `env` set for `klobuk`.
fn doctor_gates_with(gates: &str, env: &[(&str, &str)]) -> serde_json::Value {
    let r = Repo::initialised();
    let cfg = r.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, format!("{s}\n{gates}")).unwrap();
    let mut c = r.klobuk();
    c.envs(env.iter().copied());
    let out = c.args(["repo", "doctor", "--json"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let envelope: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let found = check(&envelope["result"], "gates").clone();
    assert_eq!(found["required"], false, "a warning, never a failure: {found}");
    found
}

#[test]
fn doctor_warns_about_a_gate_program_that_is_not_installed() {
    let found = doctor_gates(
        "[[gate]]\nname = \"lint\"\ncmd = [\"klobuk-no-such-program\", \"check\"]\n\
         [[gate]]\nname = \"head\"\ncmd = [\"git\", \"--version\"]\n",
    );
    assert_eq!(found["ok"], false, "{found}");
    let detail = found["detail"].as_str().unwrap();
    for part in ["gate `lint`", "`klobuk-no-such-program` is not installed", "PATH"] {
        assert!(detail.contains(part), "missing {part}: {detail}");
    }
    assert!(!detail.contains("gate `head`"), "{detail}");
}

/// `cargo` is there, the subcommand is not: the program that is missing is `cargo-<name>`.
#[test]
fn doctor_names_the_install_command_of_a_missing_cargo_subcommand() {
    let found = doctor_gates(
        "[[gate]]\nname = \"test\"\ncmd = [\"cargo\", \"klobuk-no-such-subcommand\", \"run\"]\n",
    );
    assert_eq!(found["ok"], false, "{found}");
    let detail = found["detail"].as_str().unwrap();
    for part in [
        "gate `test`",
        "`cargo-klobuk-no-such-subcommand` is not installed",
        "cargo install cargo-klobuk-no-such-subcommand",
    ] {
        assert!(detail.contains(part), "missing {part}: {detail}");
    }
}

#[test]
fn doctor_accepts_installed_gate_programs_and_built_in_cargo_commands() {
    let found = doctor_gates(
        "[[gate]]\nname = \"head\"\ncmd = [\"git\", \"--version\"]\n\
         [[gate]]\nname = \"test\"\ncmd = [\"cargo\", \"test\", \"--workspace\"]\n",
    );
    assert_eq!(found["ok"], true, "{found}");
}

/// CI sets `CARGO_TERM_COLOR=always`, which colours the names `cargo --list` prints.
#[test]
fn doctor_reads_the_cargo_commands_when_cargo_is_told_to_colour() {
    let found = doctor_gates_with(
        "[[gate]]\nname = \"test\"\ncmd = [\"cargo\", \"test\"]\n",
        &[("CARGO_TERM_COLOR", "always")],
    );
    assert_eq!(found["ok"], true, "{found}");
}

#[test]
fn doctor_lists_a_folder_under_worktrees_that_git_does_not_know() {
    let r = Repo::initialised();
    let report = |r: &Repo| {
        let out = r.klobuk().args(["repo", "doctor", "--json"]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "a leftover only warns");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        check(&v["result"], "worktrees").clone()
    };
    assert_eq!(report(&r)["ok"], true, "no .worktrees/ yet");

    common::git(r.path(), &["commit", "-q", "--allow-empty", "-m", "base"]);
    common::git(
        r.path(),
        &["worktree", "add", "-q", ".worktrees/kept", "-b", "kept"],
    );
    common::git(
        r.path(),
        &["worktree", "add", "-q", ".worktrees/broken", "-b", "broken"],
    );
    std::fs::remove_file(r.path().join(".worktrees/broken/.git")).unwrap();
    std::fs::create_dir_all(r.path().join(".worktrees/kb-12/.claude")).unwrap();
    let c = report(&r);
    assert_eq!(c["ok"], false, "{c}");
    assert_eq!(c["required"], false, "{c}");
    let d = c["detail"].as_str().unwrap();
    assert!(d.contains(".worktrees/broken, .worktrees/kb-12;"), "{d}");
    assert!(!d.contains("kept"), "{d}");
    assert!(
        d.contains("delete the folder") && d.contains("git worktree prune"),
        "{d}"
    );
}

const NEWER: &str = "new release 99.0.0: https://github.com/numikel/klobuk/releases/tag/v99.0.0";

#[test]
fn doctor_names_a_newer_release_asking_once_a_day_and_not_at_all_when_turned_off() {
    let r = Repo::initialised();
    let (url, requests) = common::release_server("v99.0.0");
    let doctor = |args: &[&str]| {
        let out = r
            .klobuk()
            .args(["repo", "doctor"])
            .args(args)
            .env(common::ENV_UPDATE_URL, &url)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "a newer release never fails doctor");
        String::from_utf8(out.stdout).unwrap()
    };
    let text = doctor(&[]);
    assert!(text.contains(&format!("warn update     {NEWER}\n")), "{text}");
    let v: serde_json::Value = serde_json::from_str(&doctor(&["--json"])).unwrap();
    let c = check(&v["result"], "update");
    assert_eq!(
        (c["ok"].clone(), c["required"].clone(), c["detail"].clone()),
        (false.into(), false.into(), NEWER.into())
    );
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);

    r.set_config("updates.check", "false");
    std::fs::remove_file(r.path().join("update-check.json")).unwrap();
    let text = doctor(&[]);
    assert!(!text.contains("update"), "{text}");
    assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[test]
fn doctor_says_nothing_about_the_same_release_an_older_one_or_no_answer() {
    let same = format!("v{}", env!("CARGO_PKG_VERSION"));
    // nothing listens on port 9 of this machine
    let unreachable = "http://127.0.0.1:9/latest".to_string();
    for url in [
        common::release_server(&same).0,
        common::release_server("v0.0.1").0,
        unreachable,
    ] {
        let r = Repo::initialised();
        let out = r
            .klobuk()
            .args(["repo", "doctor"])
            .env(common::ENV_UPDATE_URL, url)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(!text.contains("update") && !text.contains("release"), "{text}");
        assert!(r.path().join("update-check.json").exists(), "the look was made");
    }
}

#[test]
fn doctor_says_where_telemetry_goes_and_when_it_last_worked_and_never_the_key() {
    let r = Repo::initialised();
    let row = |env: &[(&str, &str)]| {
        let mut c = r.klobuk();
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("OTEL_") {
                c.env_remove(name);
            }
        }
        let out = c
            .args(["repo", "doctor", "--json"])
            .envs(env.iter().copied())
            .env("OTEL_EXPORTER_OTLP_HEADERS", "authorization=Bearer INVENTED-KEY")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!text.contains("INVENTED-KEY"), "{text}");
        assert_eq!(out.status.code(), Some(0), "telemetry never fails doctor: {text}");
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let c = check(&v["result"], "telemetry");
        assert_eq!(c["required"], false);
        (
            c["ok"].as_bool().unwrap(),
            c["detail"].as_str().unwrap().to_string(),
        )
    };
    let address = (
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "http://user:INVENTED-KEY@collector.example:4318/otlp?token=INVENTED-KEY",
    );

    assert_eq!(
        row(&[address]),
        (true, "off ([telemetry] enabled = false)".into())
    );

    r.set_config("telemetry.enabled", "true");
    let traces = (
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "http://collector.example:4318/v1/traces",
    );
    assert_eq!(
        row(&[traces]),
        (
            true,
            "on: traces to collector.example:4318 (nothing sent yet); logs are off; metrics are off".into()
        )
    );
    assert_eq!(
        row(&[]),
        (
            false,
            "on, but nothing is sent: no OTEL_EXPORTER_OTLP_* variable names an address for logs, metrics or traces"
                .into()
        )
    );
    assert_eq!(
        row(&[address]),
        (
            true,
            "on: logs to collector.example:4318 (nothing sent yet), metrics to collector.example:4318 (nothing sent yet), traces to collector.example:4318 (nothing sent yet)"
                .into()
        )
    );
    std::fs::create_dir_all(r.path().join(".factory/runs")).unwrap();
    std::fs::write(
        r.path().join(".factory/runs/telemetry.json"),
        r#"{"metrics":"2026-01-15T14:03:07Z","traces":"2026-01-15T14:04:09Z"}"#,
    )
    .unwrap();
    assert_eq!(
        row(&[address, ("OTEL_LOGS_EXPORTER", "none")]),
        (
            true,
            "on: metrics to collector.example:4318 (last sent 2026-01-15T14:03:07Z), traces to collector.example:4318 (last sent 2026-01-15T14:04:09Z); logs are off"
                .into()
        )
    );
    let (ok, detail) = row(&[address, ("OTEL_EXPORTER_OTLP_LOGS_PROTOCOL", "grpc")]);
    assert!(!ok, "{detail}");
    assert!(
        detail.ends_with("; logs are not sent: klobuk speaks OTLP over HTTP only, set the protocol to http/protobuf or http/json"),
        "{detail}"
    );
}

/// The telemetry row of `repo doctor` with workers on and these `OTEL_*` variables.
fn doctor_sessions(vars: &[(&str, &str)]) -> (bool, String) {
    let r = Repo::initialised();
    r.set_config("telemetry.enabled", "true");
    r.set_config("telemetry.workers", "true");
    let mut cmd = r.klobuk();
    for (name, _) in std::env::vars().filter(|(k, _)| k.starts_with("OTEL_")) {
        cmd.env_remove(name);
    }
    let out = cmd
        .envs(vars.iter().copied())
        .args(["repo", "doctor", "--json"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let row = v["result"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "telemetry")
        .expect("a telemetry row")
        .clone();
    (
        row["ok"].as_bool().unwrap(),
        row["detail"].as_str().unwrap().to_string(),
    )
}

#[test]
fn doctor_warns_when_sessions_would_send_to_an_address_that_needs_a_key() {
    let (ok, detail) = doctor_sessions(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318")]);
    assert!(ok, "{detail}");
    assert!(
        detail.contains("sessions send metrics to 127.0.0.1:4318 and logs to 127.0.0.1:4318"),
        "{detail}"
    );
    let (ok, detail) = doctor_sessions(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://receiver.example"),
        ("OTEL_EXPORTER_OTLP_HEADERS", "authorization=sekret"),
    ]);
    assert!(!ok, "{detail}");
    assert!(
        detail.contains("without the key it needs")
            && detail.contains("point OTEL_EXPORTER_OTLP_METRICS_ENDPOINT at a Collector"),
        "{detail}"
    );
    assert!(!detail.contains("sekret"));
}

/// A repository with the tracked files `api/app.py` and `web/src/App.tsx` whose config ends with
/// `gates`.
fn gate_paths_repo(gates: &str) -> Repo {
    let r = Repo::initialised();
    for file in ["api/app.py", "web/src/App.tsx"] {
        let path = r.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "x").unwrap();
        common::git(r.path(), &["add", file]);
    }
    let cfg = r.path().join(".factory/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str(gates);
    std::fs::write(&cfg, text).unwrap();
    r
}

/// The `gate_paths` row of `repo doctor`, which never fails over it.
fn doctor_gate_paths(r: &Repo) -> Option<serde_json::Value> {
    let out = r.klobuk().args(["repo", "doctor", "--json"]).output().unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["result"]["ok"], true, "{v}");
    v["result"]["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "gate_paths")
        .cloned()
}

fn python_gate(name: &str, rest: &str) -> String {
    format!("\n[[gate]]\nname = \"{name}\"\ncmd = [\"git\", \"--version\"]\n{rest}\n")
}

#[test]
fn doctor_has_no_gate_paths_row_when_no_gate_has_paths() {
    let r = gate_paths_repo(&python_gate("api", ""));
    assert_eq!(doctor_gate_paths(&r), None);
}

#[test]
fn doctor_warns_about_a_pattern_that_matches_no_tracked_file() {
    let r = gate_paths_repo(&python_gate("api", "paths = [\"api/**\", \"backend/**\"]"));
    r.set_config("merge.verify_main_after", "true");
    // a file git does not track is not a file of the repository
    std::fs::create_dir_all(r.path().join("backend")).unwrap();
    std::fs::write(r.path().join("backend/new.py"), "x").unwrap();
    let c = doctor_gate_paths(&r).expect("a gate_paths row");
    assert_eq!((&c["ok"], &c["required"]), (&false.into(), &false.into()), "{c}");
    let detail = c["detail"].as_str().unwrap();
    assert!(
        detail.contains("gate `api`: the pattern `backend/**` matches no tracked file"),
        "{detail}"
    );
    assert!(
        detail.contains("correct it in `paths` in .factory/config.toml"),
        "{detail}"
    );
    assert!(!detail.contains("`api/**`"), "{detail}");
    assert!(!detail.contains("verify_main_after"), "{detail}");
}

#[test]
fn doctor_warns_about_paths_while_the_gates_do_not_run_on_main() {
    let r = gate_paths_repo(&python_gate("web", "paths = [\"web/**\"]"));
    let c = doctor_gate_paths(&r).expect("a gate_paths row");
    assert_eq!(c["ok"], false, "{c}");
    let detail = c["detail"].as_str().unwrap();
    assert!(
        detail.contains("no step runs all the gates together")
            && detail.contains("`klobuk config set merge.verify_main_after true`"),
        "{detail}"
    );
    assert!(!detail.contains("`when`"), "{detail}");

    // the advice works
    r.ok(&["config", "set", "merge.verify_main_after", "true"]);
    let c = doctor_gate_paths(&r).expect("a gate_paths row");
    assert_eq!(c["ok"], true, "{c}");
}

#[test]
fn doctor_names_a_gate_with_paths_that_main_would_not_run_either() {
    let r = gate_paths_repo(&python_gate(
        "web",
        "paths = [\"web/**\"]\nwhen = [\"verify\", \"merge\"]",
    ));
    for on in ["false", "true"] {
        r.set_config("merge.verify_main_after", on);
        let c = doctor_gate_paths(&r).expect("a gate_paths row");
        assert_eq!(c["ok"], false, "{c}");
        let detail = c["detail"].as_str().unwrap();
        assert!(
            detail.contains("gate `web`: add \"main\" to its `when`"),
            "{detail}"
        );
    }
}

/// The config block under the README heading about gates and `paths`, read as the program reads it.
#[test]
fn the_readme_example_of_gates_with_paths_parses_and_runs_what_it_says() {
    let readme = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md"))
        .unwrap()
        .replace("\r\n", "\n");
    let (_, section) = readme
        .split_once("#### Gates that run only for some files")
        .expect("the section");
    let block = section.split("```").nth(1).expect("a fenced block");
    let toml = block.strip_prefix("toml\n").expect("a toml block");
    let config = klobuk_core::config::Config::from_toml(toml).unwrap();

    let runs = |changed: &str| -> Vec<&str> {
        let changed = vec![changed.to_string()];
        config
            .gates
            .iter()
            .filter(|g| g.skip_reason(Some(&changed)).is_none())
            .map(|g| g.name.as_str())
            .collect()
    };
    assert_eq!(runs("api/views.py"), ["api-lint", "api-test"]);
    assert_eq!(runs("web/src/App.tsx"), ["web-install", "web-test"]);
    // data both sides use: every gate
    assert_eq!(
        runs("api/schemas/order.py"),
        ["api-lint", "api-test", "web-install", "web-test"]
    );
    assert!(runs("notes/todo.txt").is_empty());
    assert!(config.merge.verify_main_after);
}

#[test]
fn doctor_says_only_what_it_checked_about_the_gates_on_main() {
    // the second gate has no `paths` and never runs on main; this row does not look at it
    let gates = [
        python_gate("web", "paths = [\"web/**\"]"),
        python_gate("ci", "when = [\"merge\"]"),
    ]
    .concat();
    let r = gate_paths_repo(&gates);
    r.set_config("merge.verify_main_after", "true");
    let c = doctor_gate_paths(&r).expect("a gate_paths row");
    assert_eq!(c["ok"], true, "{c}");
    assert_eq!(
        c["detail"], "every pattern matches a file, and the gates with `paths` run on main",
        "{c}"
    );
}
