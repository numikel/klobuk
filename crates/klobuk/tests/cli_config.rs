mod common;

use common::Repo;
use serde_json::Value;

const NEXT_TICK: &str = "a running `klobuk serve` picks this up on its next tick";
const PLAN_ONLY: &str = "the next `klobuk plan` uses this; `klobuk serve` never does";

fn config_path(r: &Repo) -> std::path::PathBuf {
    r.path().join(".factory/config.toml")
}

fn config_bytes(r: &Repo) -> Vec<u8> {
    std::fs::read(config_path(r)).unwrap()
}

fn entry<'a>(rows: &'a [Value], key: &str) -> &'a Value {
    rows.iter()
        .find(|row| row["key"] == key)
        .unwrap_or_else(|| panic!("no {key} in {rows:?}"))
}

#[test]
fn show_lists_every_editable_key_with_current_values() {
    let r = Repo::initialised();
    let res = r.ok(&["config", "show"]);
    let rows = res.as_array().unwrap_or_else(|| panic!("{res}"));
    let shown: Vec<&str> = rows.iter().map(|row| row["key"].as_str().unwrap()).collect();
    let editable: Vec<&str> = klobuk_core::config_edit::editable_keys()
        .iter()
        .map(|(k, _)| *k)
        .collect();
    assert_eq!(shown, editable, "{res}");
    assert_eq!(entry(rows, "merge.reuse_verification")["value"], true);
    assert_eq!(entry(rows, "merge.verify_main_after")["value"], false);
    for key in ["merge.verify_main_after", "merge.reuse_verification"] {
        let description = entry(rows, key)["description"].as_str().unwrap();
        assert!(
            description.contains("one more full gate run"),
            "{key}: {description}"
        );
    }
    assert_eq!(entry(rows, "gate.max_rounds")["value"], 2);
    assert_eq!(entry(rows, "gate.slow_tests")["value"], Value::Null);
    assert_eq!(entry(rows, "gate.slow_after_s")["value"], Value::Null);
    assert_eq!(entry(rows, "serve.interval_s")["value"], 10);
    assert_eq!(entry(rows, "serve.max_ticks")["value"], Value::Null);
    assert_eq!(
        entry(rows, "merge.clean_after")["value"],
        serde_json::json!(["worktree", "review_worktrees"]),
        "{res}"
    );
    assert_eq!(entry(rows, "worker.remote_control")["value"], false);
    assert_eq!(entry(rows, "worker.self_test")["value"], "targeted");
    let described = entry(rows, "worker.self_test")["description"].as_str().unwrap();
    assert!(
        described.contains("targeted") && described.contains("full") && described.contains("verification"),
        "{described}"
    );
    assert_eq!(entry(rows, "notify.on_new")["value"], true);
    assert_eq!(entry(rows, "notify.after_minutes")["value"], 15);
    assert_eq!(entry(rows, "notify.every_minutes")["value"], 30);

    assert_eq!(entry(rows, "scheduler.max_parallel")["value"], 3);
    assert_eq!(entry(rows, "scheduler.max_waiting")["value"], 3);
    assert_eq!(entry(rows, "review.required")["value"], false);
    assert_eq!(entry(rows, "review.model")["value"], "opus");
    assert_eq!(entry(rows, "merge.target")["value"], "local");
    assert_eq!(entry(rows, "worker.budget_usd")["value"], 5.0);
    assert_eq!(entry(rows, "worker.model")["value"], Value::Null);
    for row in rows {
        assert!(
            !row["description"].as_str().unwrap_or_default().is_empty(),
            "{row}"
        );
    }

    let human = r.klobuk().args(["config", "show"]).output().unwrap();
    assert_eq!(human.status.code(), Some(0));
    let text = String::from_utf8_lossy(&human.stdout);
    for key in ["planner.model", "review.max_rounds", "merge.verify_main_after"] {
        assert!(text.contains(key), "{key} missing in {text}");
    }
}

#[test]
fn set_changes_a_value_and_keeps_comments() {
    let r = Repo::initialised();
    let before = String::from_utf8(config_bytes(&r)).unwrap();
    assert!(before.contains("max_parallel = 3"), "{before}");

    let res = r.ok(&["config", "set", "scheduler.max_parallel", "5"]);
    assert_eq!(res["key"], "scheduler.max_parallel", "{res}");
    assert_eq!(res["old"], 3, "{res}");
    assert_eq!(res["new"], 5, "{res}");

    let after = String::from_utf8(config_bytes(&r)).unwrap();
    assert!(after.contains("max_parallel = 5"), "{after}");
    assert!(after.contains("# concurrent workers"), "{after}");
    assert!(after.starts_with("# Klobuk configuration"), "{after}");
    assert_eq!(
        after.replace("max_parallel = 5", "max_parallel = 3"),
        before,
        "only the value may differ"
    );
}

#[test]
fn set_prints_old_and_new_values_and_says_a_running_serve_picks_them_up() {
    let r = Repo::initialised();
    let out = r
        .klobuk()
        .args(["config", "set", "merge.target", "github"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("merge.target"), "{text}");
    assert!(text.contains("local") && text.contains("github"), "{text}");
    assert!(text.contains(NEXT_TICK), "{text}");
    assert!(
        !text.contains("restart"),
        "a reloaded key needs no restart: {text}"
    );

    let res = r.ok(&["config", "set", "merge.target", "local"]);
    assert_eq!(
        (res["old"].as_str(), res["new"].as_str()),
        (Some("github"), Some("local"))
    );
    assert_eq!(res["note"], NEXT_TICK, "{res}");
}

/// The help speaks for all keys at once, so it is held against what `config_edit` says of each.
#[test]
fn the_help_of_config_set_agrees_with_when_each_key_applies() {
    use klobuk_core::config_edit::{applies, editable_keys, Applies};

    let out = assert_cmd::Command::cargo_bin("klobuk")
        .unwrap()
        .args(["config", "set", "--help"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let help = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    let restart: Vec<&str> = editable_keys()
        .iter()
        .map(|(key, _)| *key)
        .filter(|key| applies(key) == Applies::Restart)
        .collect();
    if restart.is_empty() {
        assert!(help.contains("No key needs a restart"), "{help}");
    }
    assert!(help.contains("on its next tick"), "{help}");
    for (key, _) in editable_keys() {
        match applies(key) {
            // the rule the help states for every key it does not name
            Applies::NextTick => {}
            Applies::NextPlan => assert!(
                key.starts_with("planner.") && help.contains("`planner.*`"),
                "{key}: {help}"
            ),
            Applies::NextQuestion | Applies::Restart => {
                assert!(help.contains(&format!("`{key}`")), "{key}: {help}");
            }
        }
    }
}

#[test]
fn every_key_a_serve_tick_reloads_says_so_and_never_hints_at_a_restart() {
    let r = Repo::initialised();
    for (key, value) in [
        ("worker.model", "sonnet"),
        ("worker.budget_usd", "4"),
        ("review.model", "haiku"),
        ("review.required", "true"),
        ("review.max_rounds", "3"),
        ("scheduler.max_parallel", "2"),
        ("merge.verify_main_after", "true"),
        ("merge.reuse_verification", "false"),
        ("merge.clean_after", "[\"worktree\", \"branch\"]"),
        ("worker.remote_control", "true"),
        ("worker.self_test", "full"),
        ("notify.on_new", "false"),
        ("notify.after_minutes", "10"),
        ("notify.every_minutes", "0"),
    ] {
        let res = r.ok(&["config", "set", key, value]);
        assert_eq!(res["note"], NEXT_TICK, "{key}: {res}");
    }
}

#[test]
fn self_test_takes_targeted_and_full_and_refuses_anything_else_without_touching_the_file() {
    let r = Repo::initialised();
    let res = r.ok(&["config", "set", "worker.self_test", "full"]);
    assert_eq!(
        (res["old"].as_str(), res["new"].as_str()),
        (Some("targeted"), Some("full"))
    );
    let res = r.ok(&["config", "set", "worker.self_test", "targeted"]);
    assert_eq!(
        (res["old"].as_str(), res["new"].as_str()),
        (Some("full"), Some("targeted"))
    );
    let before = config_bytes(&r);
    let (code, _, _) = r.err(&["config", "set", "worker.self_test", "everything"]);
    assert_ne!(code, 0);
    assert_eq!(config_bytes(&r), before, "a refused value writes nothing");
}

#[test]
fn a_planner_key_says_only_klobuk_plan_reads_it() {
    let r = Repo::initialised();
    let res = r.ok(&["config", "set", "planner.budget_usd", "2"]);
    assert_eq!(res["note"], PLAN_ONLY, "{res}");
    let out = r
        .klobuk()
        .args(["config", "set", "planner.model", "sonnet"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(PLAN_ONLY), "{text}");
    assert!(!text.contains("restart"), "{text}");
}

#[test]
fn every_model_key_takes_fable_and_the_descriptions_name_it() {
    let r = Repo::initialised();
    for key in ["worker.model", "review.model", "planner.model"] {
        let res = r.ok(&["config", "set", key, "fable"]);
        assert_eq!(res["new"], "fable", "{key}: {res}");
    }
    let shown = r.ok(&["config", "show"]);
    let rows = shown.as_array().unwrap();
    for key in ["worker.model", "review.model", "planner.model"] {
        assert_eq!(entry(rows, key)["value"], "fable", "{key}");
        let description = entry(rows, key)["description"].as_str().unwrap();
        assert!(description.contains("fable"), "{key}: {description}");
    }
    // a full model id is still taken as it is
    let res = r.ok(&["config", "set", "worker.model", "claude-fable-5-2"]);
    assert_eq!(res["new"], "claude-fable-5-2", "{res}");
}

#[test]
fn the_budget_keys_say_where_the_cost_comes_from() {
    let r = Repo::initialised();
    let shown = r.ok(&["config", "show"]);
    let rows = shown.as_array().unwrap();
    for key in ["worker.budget_usd", "planner.budget_usd"] {
        let description = entry(rows, key)["description"].as_str().unwrap();
        assert!(
            description.contains("as reported by Claude Code"),
            "{key}: {description}"
        );
    }
}

#[test]
fn the_config_template_lists_the_models_it_comments_on() {
    let r = Repo::initialised();
    let text = String::from_utf8(config_bytes(&r)).unwrap();
    for line in text
        .lines()
        .filter(|l| l.trim_start_matches("# ").starts_with("model = "))
    {
        assert!(line.contains("fable"), "{line}");
    }
}

#[test]
fn set_writes_utf8_without_bom_and_with_lf_endings() {
    let r = Repo::initialised();
    let crlf = format!(
        "\u{feff}{}",
        String::from_utf8(config_bytes(&r)).unwrap().replace('\n', "\r\n")
    );
    std::fs::write(config_path(&r), crlf).unwrap();

    r.ok(&["config", "set", "review.required", "true"]);

    let bytes = config_bytes(&r);
    assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]), "BOM written");
    assert!(!bytes.contains(&b'\r'), "CR written");
    assert!(String::from_utf8(bytes).unwrap().contains("required = true"));
}

#[test]
fn set_adds_a_value_for_a_key_that_is_not_in_the_file() {
    let r = Repo::initialised();
    let res = r.ok(&["config", "set", "worker.model", "sonnet"]);
    assert_eq!(res["old"], Value::Null, "{res}");
    assert_eq!(res["new"], "sonnet", "{res}");
    let shown = r.ok(&["config", "show"]);
    assert_eq!(
        entry(shown.as_array().unwrap(), "worker.model")["value"],
        "sonnet"
    );
}

#[test]
fn unknown_key_exits_1_and_leaves_the_file_untouched() {
    let r = Repo::initialised();
    let before = config_bytes(&r);
    let (code, ecode, msg) = r.err(&["config", "set", "repo.prefix", "zzz"]);
    assert_eq!((code, ecode.as_str()), (1, "validation"), "{msg}");
    assert!(msg.contains("repo.prefix"), "{msg}");
    assert_eq!(config_bytes(&r), before);

    let out = r
        .klobuk()
        .args(["config", "set", "nope.nothing", "1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("error:"));
    assert_eq!(config_bytes(&r), before);
}

#[test]
fn invalid_value_exits_1_and_leaves_the_file_untouched() {
    let r = Repo::initialised();
    let before = config_bytes(&r);
    for (key, value) in [
        ("scheduler.max_parallel", "0"),
        ("scheduler.max_waiting", "0"),
        ("scheduler.max_parallel", "many"),
        ("review.required", "maybe"),
        ("merge.target", "mars"),
    ] {
        let (code, ecode, msg) = r.err(&["config", "set", key, value]);
        assert_eq!((code, ecode.as_str()), (1, "validation"), "{key}={value}: {msg}");
        assert_eq!(config_bytes(&r), before, "{key}={value} changed the file");
    }
}

#[test]
fn set_without_a_value_is_a_usage_error() {
    let r = Repo::initialised();
    let before = config_bytes(&r);
    let (code, ecode, _) = r.err(&["config", "set", "scheduler.max_parallel"]);
    assert_eq!((code, ecode.as_str()), (2, "usage"));
    assert_eq!(config_bytes(&r), before);
}

#[test]
fn without_a_repository_config_commands_fail_with_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let r = Repo { dir };
    let (code, ecode, _) = r.err(&["config", "show"]);
    assert_eq!((code, ecode.as_str()), (1, "not_found"));
}

#[test]
fn set_is_refused_inside_a_worker_run_but_show_is_allowed() {
    let r = Repo::initialised();
    let before = config_bytes(&r);

    let out = r
        .klobuk()
        .env("KLOBUK_RUN", "01RUN")
        .args(["config", "set", "scheduler.max_parallel", "9", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["error"]["code"], "forbidden", "{v}");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("refused inside a worker run"),
        "{v}"
    );
    assert_eq!(config_bytes(&r), before);

    let shown = r
        .klobuk()
        .env("KLOBUK_RUN", "01RUN")
        .args(["config", "show", "--json"])
        .output()
        .unwrap();
    assert_eq!(shown.status.code(), Some(0));
}

#[test]
fn set_changes_the_reminder_minutes_and_keeps_the_commented_command() {
    let r = Repo::initialised();
    let res = r.ok(&["config", "set", "notify.after_minutes", "5"]);
    assert_eq!(res["old"], 15, "{res}");
    assert_eq!(res["new"], 5, "{res}");
    r.ok(&["config", "set", "notify.every_minutes", "0"]);

    let after = String::from_utf8(config_bytes(&r)).unwrap();
    assert!(after.contains("after_minutes = 5"), "{after}");
    assert!(after.contains("every_minutes = 0"), "{after}");
    assert!(
        after.contains("# command = [\"pwsh\", \"-File\", \"notify.ps1\"]"),
        "the command stays a comment: {after}"
    );
    let rows = r.ok(&["config", "show"]);
    let rows = rows.as_array().unwrap();
    assert_eq!(entry(rows, "notify.after_minutes")["value"], 5);
    assert_eq!(entry(rows, "notify.every_minutes")["value"], 0);
}

#[test]
fn set_switches_the_immediate_notification_off_without_touching_the_reminders() {
    let r = Repo::initialised();
    let res = r.ok(&["config", "set", "notify.on_new", "false"]);
    assert_eq!(res["old"], true, "{res}");
    assert_eq!(res["new"], false, "{res}");

    let after = String::from_utf8(config_bytes(&r)).unwrap();
    assert!(after.contains("on_new = false"), "{after}");
    assert!(after.contains("after_minutes = 15"), "{after}");
    assert!(
        after.contains("notify at once"),
        "the comment on the line stays: {after}"
    );
    let rows = r.ok(&["config", "show"]);
    let rows = rows.as_array().unwrap();
    assert_eq!(entry(rows, "notify.on_new")["value"], false);
    assert_eq!(entry(rows, "notify.after_minutes")["value"], 15);

    let (code, _, _) = r.err(&["config", "set", "notify.on_new", "maybe"]);
    assert_eq!(code, 1, "only a boolean is accepted");
}

/// `gate.*` keys live in the `[[gate]]` named `test`, an array of tables: `show` and `set` must read
/// the value there (not report `(unset)` for a key that is set) and refuse a config without it.
#[test]
fn gate_keys_are_set_read_and_unset_on_the_gate_named_test() {
    let r = Repo::initialised();
    let (code, ecode, msg) = r.err(&["config", "set", "gate.slow_tests", "3"]);
    assert_eq!((code, ecode.as_str()), (1, "validation"), "{msg}");
    assert!(msg.contains("[[gate]]"), "{msg}");

    let path = config_path(&r);
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str(
        "\n[[gate]]\nname = \"fmt\"\ncmd = [\"true\"]\n\n[[gate]]\nname = \"test\"\ncmd = [\"true\"]\n",
    );
    std::fs::write(&path, text).unwrap();

    let res = r.ok(&["config", "set", "gate.slow_tests", "3"]);
    assert_eq!(
        (res["old"].clone(), res["new"].clone()),
        (Value::Null, serde_json::json!(3)),
        "{res}"
    );
    r.ok(&["config", "set", "gate.slow_after_s", "300"]);
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(
        after.contains("slow_tests = 3") && after.contains("slow_after_s = 300"),
        "{after}"
    );
    let gates = klobuk_core::Config::from_toml(&after).unwrap().gates;
    assert_eq!(gates[0].slow_tests, None, "the fmt gate is untouched: {after}");
    assert_eq!(
        (gates[1].slow_tests, gates[1].slow_after_s),
        (Some(3), Some(300)),
        "{after}"
    );

    let rows = r.ok(&["config", "show"]);
    let rows = rows.as_array().unwrap();
    assert_eq!(entry(rows, "gate.slow_tests")["value"], 3);
    assert_eq!(entry(rows, "gate.slow_after_s")["value"], 300);

    let (code, _, _) = r.err(&["config", "set", "gate.slow_tests", "0"]);
    assert_eq!(code, 1, "0 is refused");
}

#[test]
fn a_negative_reminder_delay_and_the_command_list_are_refused() {
    let r = Repo::initialised();
    let before = config_bytes(&r);
    for bad in ["soon", "1.5"] {
        let (code, _, _) = r.err(&["config", "set", "notify.after_minutes", bad]);
        assert_eq!(code, 1, "{bad}");
    }
    let (code, _, message) = r.err(&["config", "set", "notify.command", "[\"x\"]"]);
    assert_eq!(code, 1);
    assert!(message.contains("notify.command"), "{message}");
    assert_eq!(config_bytes(&r), before, "a refused edit leaves the file alone");
}

#[test]
fn the_usage_reserves_are_listed_edited_and_kept_within_0_to_50() {
    let r = Repo::initialised();
    for key in ["limits.five_hour_reserve_pct", "limits.weekly_reserve_pct"] {
        let rows = r.ok(&["config", "show"]);
        assert_eq!(entry(rows.as_array().unwrap(), key)["value"], 10, "{key}");
        r.ok(&["config", "set", key, "0"]);
        r.ok(&["config", "set", key, "50"]);
        for bad in ["51", "many"] {
            let (code, ecode, msg) = r.err(&["config", "set", key, bad]);
            assert_eq!((code, ecode.as_str()), (1, "validation"), "{key} {bad}: {msg}");
        }
    }
    let text = String::from_utf8(config_bytes(&r)).unwrap();
    assert!(
        text.contains("five_hour_reserve_pct = 50") && text.contains("weekly_reserve_pct = 50"),
        "{text}"
    );
}

#[test]
fn set_changes_clean_after_as_a_list_and_refuses_an_unknown_kind() {
    let r = Repo::initialised();
    let res = r.ok(&[
        "config",
        "set",
        "merge.clean_after",
        "[\"worktree\", \"branch\", \"review_worktrees\"]",
    ]);
    assert_eq!(
        res["old"],
        serde_json::json!(["worktree", "review_worktrees"]),
        "{res}"
    );
    assert_eq!(
        res["new"],
        serde_json::json!(["worktree", "branch", "review_worktrees"]),
        "{res}"
    );
    let after = String::from_utf8(config_bytes(&r)).unwrap();
    assert!(
        after.contains("clean_after = [\"worktree\", \"branch\", \"review_worktrees\"]"),
        "{after}"
    );
    assert!(
        after.contains("git branch -d"),
        "the comment on the line stays: {after}"
    );

    r.ok(&["config", "set", "merge.clean_after", "[]"]);
    let rows = r.ok(&["config", "show"]);
    assert_eq!(
        entry(rows.as_array().unwrap(), "merge.clean_after")["value"],
        serde_json::json!([])
    );

    let before = config_bytes(&r);
    for bad in ["[\"remote_branch\"]", "worktree"] {
        let (code, ecode, _) = r.err(&["config", "set", "merge.clean_after", bad]);
        assert_eq!((code, ecode.as_str()), (1, "validation"), "{bad}");
        assert_eq!(config_bytes(&r), before, "{bad} changed the file");
    }
}

// ---- the hint about an uncommitted configuration (asf-244) -----------------------------------------

fn commit_all(r: &Repo) {
    common::git(r.path(), &["add", "."]);
    common::git(r.path(), &["commit", "-q", "-m", "factory"]);
}

fn head(r: &Repo) -> String {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(r.path())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Types `command` into the shell of the platform, in `dir`: Windows PowerShell 5.1 or `sh`.
fn in_shell(dir: &std::path::Path, command: &str) {
    use std::io::Write;
    let mut c = if cfg!(windows) {
        let mut c = std::process::Command::new("powershell.exe");
        c.args(["-NoProfile", "-NonInteractive", "-Command", "-"]);
        c
    } else {
        std::process::Command::new("sh")
    };
    let mut child = c
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{command}").unwrap();
    assert!(child.wait().unwrap().success(), "the shell refused: {command}");
}

#[test]
fn set_on_a_tracked_config_says_it_is_uncommitted_and_commits_nothing() {
    let r = Repo::initialised();
    commit_all(&r);
    let before = head(&r);

    let res = r.ok(&["config", "set", "scheduler.max_parallel", "4"]);
    let hint = &res["uncommitted"];
    assert_eq!(
        hint["files"],
        serde_json::json!([".factory/config.toml"]),
        "{res}"
    );
    assert_eq!(
        hint["commands"],
        serde_json::json!([
            "git add .factory/config.toml",
            "git commit -m \"chore: commit local changes\" -- .factory/config.toml",
        ]),
        "{res}"
    );
    let message = hint["message"].as_str().unwrap();
    assert!(message.contains("will not be merged"), "{message}");
    assert_eq!(head(&r), before, "nothing is committed");

    let out = r
        .klobuk()
        .args(["config", "set", "scheduler.max_parallel", "5"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("scheduler.max_parallel: 4 -> 5\n"), "{text}");
    for command in hint["commands"].as_array().unwrap() {
        let command = command.as_str().unwrap();
        assert!(
            text.lines().any(|l| l.trim() == command),
            "each command has its own line: {text}"
        );
    }
    assert!(!text.contains("&&"), "{text}");
    assert_eq!(head(&r), before, "nothing is committed");
}

#[test]
fn the_commands_of_the_hint_commit_the_change_in_the_shell() {
    let r = Repo::initialised();
    commit_all(&r);
    let before = head(&r);
    let res = r.ok(&["config", "set", "scheduler.max_parallel", "4"]);
    for command in res["uncommitted"]["commands"].as_array().unwrap() {
        in_shell(r.path(), command.as_str().unwrap());
    }
    assert_ne!(head(&r), before);
    let res = r.ok(&["config", "set", "scheduler.max_parallel", "4"]);
    assert_eq!(res["uncommitted"], Value::Null, "{res}");

    // the Config view of the TUI puts both on one line when they fit
    let before = head(&r);
    let res = r.ok(&["config", "set", "scheduler.max_parallel", "5"]);
    let commands: Vec<&str> = res["uncommitted"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    in_shell(r.path(), &commands.join("; "));
    assert_ne!(head(&r), before);
}

#[test]
fn set_gives_no_hint_when_no_merge_could_trip_over_the_config() {
    // git does not track the file yet
    let r = Repo::initialised();
    let res = r.ok(&["config", "set", "scheduler.max_parallel", "4"]);
    assert_eq!(res["uncommitted"], Value::Null, "{res}");

    // the change goes back to the committed value
    commit_all(&r);
    r.ok(&["config", "set", "scheduler.max_parallel", "6"]);
    let res = r.ok(&["config", "set", "scheduler.max_parallel", "4"]);
    assert_eq!(res["uncommitted"], Value::Null, "{res}");
}

/// The queue pulls the main checkout with the github target, and git refuses the pull over an
/// uncommitted file that the merged branch changed.
#[test]
fn a_github_target_repository_warns_too() {
    let r = Repo::initialised();
    commit_all(&r);
    let res = r.ok(&["config", "set", "merge.target", "github"]);
    let hint = &res["uncommitted"];
    assert_eq!(
        hint["files"],
        serde_json::json!([".factory/config.toml"]),
        "{res}"
    );
    let message = hint["message"].as_str().unwrap();
    assert!(
        message.contains("cannot pull a merged branch that changes this file"),
        "{message}"
    );
    assert!(!message.contains("will not be merged"), "{message}");
}

#[test]
fn the_commands_quote_an_awkward_file_name_for_the_platform_shell() {
    let r = Repo::initialised();
    let cfg = config_path(&r);
    let fake = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("runtime = \"herdr\"", "runtime = \"fake\"");
    std::fs::write(&cfg, fake).unwrap();
    let names = ["owner's notes.md", "a b; c.md"];
    for name in names {
        std::fs::write(r.path().join(name), "one\n").unwrap();
    }
    commit_all(&r);
    for name in names {
        std::fs::write(r.path().join(name), "two\n").unwrap();
    }
    let before = head(&r);
    let res = r.ok(&["serve", "--once"]);
    for command in res["uncommitted"]["commands"].as_array().unwrap() {
        in_shell(r.path(), command.as_str().unwrap());
    }
    assert_ne!(head(&r), before);
    let res = r.ok(&["serve", "--once"]);
    assert_eq!(res["uncommitted"], Value::Null, "{res}");
}

/// `git rm`, `git mv` and `git rm --cached` leave paths `git add` must not be given.
#[test]
fn the_commands_commit_staged_deletions_and_renames() {
    let r = Repo::initialised();
    let cfg = config_path(&r);
    let fake = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("runtime = \"herdr\"", "runtime = \"fake\"");
    std::fs::write(&cfg, fake).unwrap();
    for name in ["gone.md", "old.md", "kept.md"] {
        std::fs::write(r.path().join(name), format!("{name}\n")).unwrap();
    }
    commit_all(&r);
    common::git(r.path(), &["rm", "-q", "gone.md"]);
    common::git(r.path(), &["mv", "old.md", "new.md"]);
    common::git(r.path(), &["rm", "-q", "--cached", "kept.md"]);

    let res = r.ok(&["serve", "--once"]);
    for command in res["uncommitted"]["commands"].as_array().unwrap() {
        in_shell(r.path(), command.as_str().unwrap());
    }
    let res = r.ok(&["serve", "--once"]);
    assert_eq!(res["uncommitted"], Value::Null, "{res}");
    let tracked = std::process::Command::new("git")
        .args(["ls-files"])
        .current_dir(r.path())
        .output()
        .unwrap();
    let tracked = String::from_utf8_lossy(&tracked.stdout);
    let has = |name: &str| tracked.lines().any(|l| l == name);
    assert!(has("new.md"), "{tracked}");
    assert!(!has("gone.md") && !has("old.md") && !has("kept.md"), "{tracked}");
    assert!(
        r.path().join("kept.md").exists(),
        "`rm --cached` keeps the file on disk"
    );
}

// ---- the log of configuration changes (asf-271) ----------------------------------------------------

/// The `config.changed` events of the store, oldest first.
fn changes(r: &Repo) -> Vec<klobuk_core::Event> {
    use klobuk_core::IssueStore;
    let store = klobuk_store::SqliteStore::open(&r.path().join(".factory/factory.db")).unwrap();
    let mut events = store.events_since(0, usize::MAX).unwrap();
    events.retain(|e| e.kind == "config.changed");
    events
}

#[test]
fn a_change_through_the_cli_records_one_event_with_who_key_old_and_new() {
    let r = Repo::initialised();
    r.ok(&[
        "config",
        "set",
        "limits.weekly_reserve_pct",
        "20",
        "--lane",
        "orchestrator",
    ]);

    let events = changes(&r);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].actor.as_deref(), Some("orchestrator"));
    assert!(!events[0].ts.is_empty());
    assert_eq!(
        events[0].payload,
        serde_json::json!({"key": "limits.weekly_reserve_pct", "old": 10, "new": 20})
    );
}

#[test]
fn a_set_that_changes_nothing_records_nothing() {
    let r = Repo::initialised();
    r.ok(&["config", "set", "limits.weekly_reserve_pct", "10"]);
    r.ok(&["config", "set", "worker.budget_usd", "5"]);
    r.err(&["config", "set", "limits.weekly_reserve_pct", "99"]);
    assert_eq!(changes(&r).len(), 0);
}

#[test]
fn the_commit_rules_are_listed_off_and_set_like_the_other_keys() {
    let r = Repo::initialised();
    let res = r.ok(&["config", "show"]);
    let rows = res.as_array().unwrap();
    assert_eq!(entry(rows, "commits.max_subject_chars")["value"], Value::Null);
    assert_eq!(entry(rows, "commits.conventional_subject")["value"], false);
    assert_eq!(
        entry(rows, "commits.forbidden_trailers")["value"],
        serde_json::json!([])
    );

    r.ok(&["config", "set", "commits.max_subject_chars", "72"]);
    r.ok(&["config", "set", "commits.conventional_subject", "true"]);
    r.ok(&["config", "set", "commits.forbidden_trailers", "[\"Made-with:*\"]"]);
    let res = r.ok(&["config", "show"]);
    let rows = res.as_array().unwrap();
    assert_eq!(entry(rows, "commits.max_subject_chars")["value"], 72);
    assert_eq!(entry(rows, "commits.conventional_subject")["value"], true);
    assert_eq!(
        entry(rows, "commits.forbidden_trailers")["value"],
        serde_json::json!(["Made-with:*"])
    );

    let before = config_bytes(&r);
    for (key, bad) in [
        ("commits.max_subject_chars", "0"),
        ("commits.forbidden_trailers", "Made-with:*"),
    ] {
        r.err(&["config", "set", key, bad]);
    }
    assert_eq!(config_bytes(&r), before);
}

#[test]
fn the_battery_floor_is_off_by_default_and_is_set_within_0_to_100() {
    let r = Repo::initialised();
    let shown = r.ok(&["config", "show"]);
    let rows = shown.as_array().unwrap();
    assert_eq!(entry(rows, "serve.min_battery_percent")["value"], 0);
    let set = r.ok(&["config", "set", "serve.min_battery_percent", "30"]);
    assert_eq!(set["note"], NEXT_TICK, "{set}");
    let before = config_bytes(&r);
    let refused = r
        .klobuk()
        .args(["config", "set", "serve.min_battery_percent", "101"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(config_bytes(&r), before);
}
