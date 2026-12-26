mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{git, Repo};
use klobuk_core::*;
use klobuk_runtime::FakeRuntime;
use klobuk_store::SqliteStore;

struct F {
    repo: Repo,
    issue: String,
}

/// Initialised repo on the fake runtime with `src/lib.rs` + `Cargo.toml` committed and a ready issue scoped to `src/**`.
fn setup() -> F {
    let repo = Repo::initialised();
    let cfg = repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("runtime = \"herdr\"", "runtime = \"fake\"");
    std::fs::write(&cfg, s).unwrap();
    std::fs::create_dir_all(repo.path().join("src")).unwrap();
    std::fs::write(repo.path().join("src/lib.rs"), "pub fn a() {}\n").unwrap();
    std::fs::write(repo.path().join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    git(repo.path(), &["add", "."]);
    git(repo.path(), &["commit", "-q", "-m", "files"]);
    let issue = repo.create_issue(
        "add greeting",
        &["--ready", "--scope", "src/**", "--accept", "prints hello"],
    );
    F { repo, issue }
}

fn fake(f: &F) -> FakeRuntime {
    FakeRuntime::new(f.repo.path().join(".factory/fake-runtime.json"))
}

fn store(f: &F) -> SqliteStore {
    SqliteStore::open(&f.repo.path().join(".factory/factory.db")).unwrap()
}

fn active_run(f: &F) -> Run {
    store(f)
        .runs(Some(&f.issue.parse().unwrap()), false)
        .unwrap()
        .into_iter()
        .last()
        .unwrap()
}

fn wt(f: &F) -> PathBuf {
    f.repo.path().join(".worktrees").join(&f.issue)
}

fn ops(f: &F) -> Vec<String> {
    fake(f).log().into_iter().map(|e| e.op).collect()
}

fn commit_in(dir: &Path, rel: &str, content: &str) {
    if let Some(p) = Path::new(rel).parent() {
        std::fs::create_dir_all(dir.join(p)).unwrap();
    }
    std::fs::write(dir.join(rel), content).unwrap();
    git(dir, &["add", rel]);
    git(
        dir,
        &[
            "-c",
            "user.name=w",
            "-c",
            "user.email=w@x",
            "commit",
            "-q",
            "-m",
            &format!("add {rel}"),
        ],
    );
}

#[test]
fn start_happy_path_creates_worktree_files_workspace_and_agent() {
    let f = setup();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working");
    assert_eq!(res["run"]["branch"], "feat/asf-1");
    assert_eq!(res["run"]["worktree"], ".worktrees/asf-1");
    assert_eq!(res["workspace_id"], "f:w1");
    assert_eq!(res["pane_id"], "f:p1");
    let run_id = res["run"]["id"].as_str().unwrap().to_string();

    // claim + worktree + branch
    let claims = store(&f).active_claims().unwrap();
    assert_eq!(claims[0].worker, "asf-1");
    assert_eq!(claims[0].run_id.as_deref(), Some(run_id.as_str()));
    assert!(wt(&f).join("src/lib.rs").exists());
    let branch = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(wt(&f))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "feat/asf-1");

    // brief, settings, CLAUDE.local.md
    // brief + settings live inside the worktree (the worker's cwd) under the gitignored .factory/runs/
    let runs_dir = wt(&f).join(".factory").join("runs").join("asf-1");
    let brief = std::fs::read_to_string(runs_dir.join("brief.md")).unwrap();
    assert!(brief.contains("add greeting") && brief.contains("prints hello") && brief.contains("src/**"));
    let settings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(runs_dir.join("settings.json")).unwrap()).unwrap();
    assert!(settings["permissions"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v == "Edit(src/**)"));
    let hook_cmd = settings["hooks"]["Stop"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(
        hook_cmd.ends_with("hook stop") && !hook_cmd.contains(' ') || hook_cmd.matches(' ').count() == 2,
        "the Stop hook command is not `<binary> hook stop`"
    );
    assert!(wt(&f).join("CLAUDE.local.md").exists());
    let exclude = std::fs::read_to_string(f.repo.path().join(".git/info/exclude")).unwrap();
    assert!(exclude.lines().any(|l| l == "CLAUDE.local.md"));

    // runtime calls
    let log = fake(&f).log();
    let ops: Vec<&str> = log.iter().map(|e| e.op.as_str()).collect();
    assert_eq!(
        ops,
        // the last read confirms from the pane that the prompt left the input box
        [
            "health",
            "open_workspace",
            "report",
            "start_agent",
            "prompt",
            "read_visible"
        ],
        "{ops:?}"
    );
    let env = &log[1].args["env"];
    assert!(
        env.as_array()
            .unwrap()
            .iter()
            .any(|p| p[0] == "KLOBUK_ISSUE" && p[1] == "asf-1"),
        "{env}"
    );
    assert!(
        env.as_array()
            .unwrap()
            .iter()
            .any(|p| p[0] == "KLOBUK_RUN" && p[1] == run_id),
        "{env}"
    );
    assert!(log[1].args["cwd"]
        .as_str()
        .unwrap()
        .replace('\\', "/")
        .ends_with(".worktrees/asf-1"));
    let args: Vec<String> = log[3].args["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap().to_string())
        .collect();
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--permission-mode" && w[1] == "auto"),
        "{args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--settings" && w[1].ends_with("settings.json") && !w[1].contains(' ')),
        "no `--settings` argument naming a settings.json without spaces"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--session-id" && w[1].len() == 36),
        "{args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--name" && w[1] == "asf-1-add-greeting"),
        "{args:?}"
    );
    assert_eq!(log[3].args["name"], "asf-1", "the Herdr agent name is unchanged");
    assert!(
        !args.iter().any(|a| a.starts_with("--remote-control")),
        "Remote Control is off by default: {args:?}"
    );
    assert!(log[4].args["text"].as_str().unwrap().contains("brief.md"));

    let run = active_run(&f);
    assert_eq!(run.state, RunState::Working);
    assert_eq!(run.workspace_id.as_deref(), Some("f:w1"));
    assert_eq!(run.agent_name.as_deref(), Some("asf-1"));
    assert_eq!(run.claude_session_id.as_deref().map(str::len), Some(36));
    assert_eq!(run.budget_usd, Some(5.0));
    assert_eq!(
        f.repo.ok(&["issue", "show", &f.issue])["issue"]["status"],
        "in-progress"
    );
}

#[test]
fn start_adds_remote_control_with_the_session_name_when_the_worker_switch_is_on() {
    let f = setup();
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    assert!(s.contains("# remote_control = false"), "{s}");
    std::fs::write(
        &cfg,
        s.replacen("[worker]\n", "[worker]\nremote_control = true\n", 1),
    )
    .unwrap();
    f.repo.ok(&["run", "start", &f.issue]);
    let log = fake(&f).log();
    let start = log.iter().find(|e| e.op == "start_agent").unwrap();
    let args: Vec<&str> = start.args["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a.as_str().unwrap())
        .collect();
    assert!(
        args.windows(2)
            .any(|w| w == ["--remote-control", "asf-1-add-greeting"]),
        "{args:?}"
    );
    assert!(
        args.windows(2).any(|w| w == ["--name", "asf-1-add-greeting"]),
        "{args:?}"
    );
}

/// The brief a started run leaves in its worktree.
fn written_brief(f: &F) -> String {
    let path = wt(f).join(".factory/runs").join(&f.issue).join("brief.md");
    std::fs::read_to_string(path).unwrap()
}

/// `klobuk run start <issue>` with the directory of the test binary first on `PATH` (`on_path`), as when it
/// is installed, or with every directory that holds a `klobuk` taken off it: the running binary is then the
/// `klobuk` a shell finds, or it is not.
fn start_with_path(f: &F, on_path: bool) {
    let mut cmd = f.repo.klobuk();
    let dir = Path::new(cmd.get_program()).parent().unwrap().to_path_buf();
    let rest = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&rest)
        .filter(|d| !d.join("klobuk.exe").is_file() && !d.join("klobuk").is_file())
        .collect();
    if on_path {
        dirs.insert(0, dir);
    }
    let out = cmd
        .env("PATH", std::env::join_paths(dirs).unwrap())
        .args(["run", "start", &f.issue, "--json"])
        .output()
        .unwrap();
    // the output of a run started with this machine's PATH can name its directories: only the code
    assert!(
        out.status.success(),
        "`run start` failed with exit code {:?}",
        out.status.code()
    );
}

/// Every text a started worker reads and may copy into a comment: the brief and `CLAUDE.local.md`.
fn worker_texts(f: &F) -> String {
    format!(
        "{}\n{}",
        written_brief(f),
        std::fs::read_to_string(wt(f).join("CLAUDE.local.md")).unwrap()
    )
}

/// The program named right before `command` in `text`, between the backticks of a quoted command.
fn program_before<'a>(text: &'a str, command: &str) -> &'a str {
    let at = text
        .find(command)
        // the text names the klobuk binary by its location on this machine: never print it
        .unwrap_or_else(|| panic!("`{command}` is not in the text"));
    text[..at].rsplit('`').next().unwrap()
}

#[test]
fn start_says_klobuk_in_every_text_a_worker_reads_when_the_binary_is_on_path() {
    let f = setup();
    start_with_path(&f, true);
    let texts = worker_texts(&f);
    for command in [
        " issue inbox",
        " issue finish",
        " issue comment",
        " issue handoff",
    ] {
        assert!(
            program_before(&texts, command) == "klobuk",
            "{command}: the program is not the bare name `klobuk`"
        );
    }
    let bin_dir = Path::new(f.repo.klobuk().get_program())
        .parent()
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/");
    assert!(!texts.contains(&bin_dir), "the binary's directory leaks");
    // only a bool leaves this closure: neither the variable's value nor the texts can be printed
    let holds_dir_of = |name: &str| {
        std::env::var_os(name).is_some_and(|dir| texts.contains(&dir.to_string_lossy().replace('\\', "/")))
    };
    assert!(!holds_dir_of("USERPROFILE"), "the directory in USERPROFILE leaks");
    assert!(!holds_dir_of("HOME"), "the directory in HOME leaks");
    // the hooks in settings.json do not depend on PATH: they keep the full path, and the permission rule for it
    let settings: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(wt(&f).join(".factory/runs").join(&f.issue).join("settings.json")).unwrap(),
    )
    .unwrap();
    let stop = settings["hooks"]["Stop"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(
        stop.contains('/') && stop.ends_with("hook stop"),
        "the Stop hook command is not `<full path> hook stop`"
    );
}

#[test]
fn start_names_the_full_path_in_every_text_when_the_binary_is_not_on_path() {
    let f = setup();
    start_with_path(&f, false);
    let texts = worker_texts(&f);
    let first = program_before(&texts, " issue inbox");
    assert!(
        first.contains('/') && first.contains("klobuk"),
        "the program is not named by its full path"
    );
    for command in [" issue finish", " issue comment", " issue handoff"] {
        assert!(
            program_before(&texts, command) == first,
            "{command}: another program than before ` issue inbox`"
        );
    }
}

#[test]
fn start_writes_a_targeted_self_check_by_default_with_the_gates_of_the_config() {
    let f = setup();
    let cfg = f.repo.path().join(".factory/config.toml");
    let mut s = std::fs::read_to_string(&cfg).unwrap();
    assert!(s.contains("self_test = \"targeted\""), "{s}");
    s.push_str("\n[[gate]]\nname = \"lint\"\ncmd = [\"ruff\", \"check\", \".\"]\n");
    std::fs::write(&cfg, s).unwrap();
    f.repo.ok(&["run", "start", &f.issue]);
    let brief = written_brief(&f);
    assert!(brief.contains("Self-check before `finish` (targeted)"), "{brief}");
    assert!(brief.contains("Do NOT run the full test suite"), "{brief}");
    assert!(brief.contains("- `lint`: `ruff check .`"), "{brief}");
}

#[test]
fn start_writes_the_full_self_check_when_the_worker_option_says_full() {
    let f = setup();
    let cfg = f.repo.path().join(".factory/config.toml");
    let out = f.repo.ok(&["config", "set", "worker.self_test", "full"]);
    assert_eq!(out["new"], "full", "{out}");
    assert!(std::fs::read_to_string(&cfg)
        .unwrap()
        .contains("self_test = \"full\""));
    f.repo.ok(&["run", "start", &f.issue]);
    let brief = written_brief(&f);
    assert!(brief.contains("Self-check before `finish` (full)"), "{brief}");
    assert!(!brief.contains("Do NOT run the full test suite"), "{brief}");
}

#[test]
fn start_twice_is_conflict_and_touches_nothing() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let (code, ecode, _) = f.repo.err(&["run", "start", &f.issue]);
    assert_eq!((code, ecode.as_str()), (3, "conflict"));
    assert_eq!(ops(&f).iter().filter(|o| *o == "open_workspace").count(), 1);
    assert_eq!(store(&f).runs(None, false).unwrap().len(), 1);
}

#[test]
fn start_backlog_issue_is_conflict() {
    let f = setup();
    let b = f.repo.create_issue("later", &[]);
    let (code, ecode, msg) = f.repo.err(&["run", "start", &b]);
    assert_eq!((code, ecode.as_str()), (3, "conflict"));
    assert!(msg.contains("backlog"), "{msg}");
    assert!(!f.repo.path().join(".worktrees").join(&b).exists());
}

#[test]
fn start_answers_trust_prompt_automatically() {
    let f = setup();
    fake(&f)
        .script(serde_json::json!({
            "start_agent": [{"error": "not_ready"}, {"state": "idle"}],
            "screen": "Quick safety check: Is this a project you created?\n > No, exit\n   Yes, I trust this folder"
        }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working");
    assert_eq!(res["trusted"], true);
    let log = fake(&f).log();
    let keys = log.iter().find(|e| e.op == "send_keys").expect("send_keys call");
    assert_eq!(keys.args["keys"], serde_json::json!(["down", "enter"]));
    assert_eq!(ops(&f).iter().filter(|o| *o == "start_agent").count(), 2);
}

#[test]
fn a_startup_timeout_after_the_trust_answer_is_judged_by_a_re_read_of_the_agent() {
    let f = setup();
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(
        &cfg,
        s.replace("auto_trust = true", "start_timeout_ms = 1\nauto_trust = true"),
    )
    .unwrap();
    fake(&f)
        .script(serde_json::json!({
            "start_agent": [{"error": "not_ready"}, {"error": "timeout"}],
            "info": [{"state": "idle"}],
            "screen": "Quick safety check: Is this a project you created?\n > No, exit\n   Yes, I trust this folder"
        }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(res["trusted"], true);
    assert_eq!(
        ops(&f).iter().filter(|o| *o == "start_agent").count(),
        2,
        "never restarted a third time"
    );
}

#[test]
fn start_blocked_for_other_reason_keeps_run_blocked_and_posts_blocker() {
    let f = setup();
    fake(&f)
        .script(serde_json::json!({ "start_agent": [{"error": "not_ready"}], "screen": "Please log in: run /login" }))
        .unwrap();
    let (code, ecode, msg) = f.repo.err(&["run", "start", &f.issue]);
    assert_eq!(code, 1);
    assert_eq!(ecode, "blocked");
    assert!(msg.contains("asf-1"), "{msg}");
    let run = active_run(&f);
    assert_eq!(run.state, RunState::Blocked);
    assert_eq!(
        store(&f).active_claims().unwrap().len(),
        1,
        "claim kept so the pane can be inspected"
    );
    let cs = store(&f).comments(&f.issue.parse().unwrap()).unwrap();
    let b = cs
        .iter()
        .find(|c| c.kind == CommentType::Blocker)
        .expect("BLOCKER");
    assert!(b.body.contains("log in"), "{}", b.body);
    assert_eq!(b.to_lane, "human");
}

#[test]
fn list_show_reply_keys_nudge() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let list = f.repo.ok(&["run", "list"]);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["issue_id"], "asf-1");
    let show = f.repo.ok(&["run", "show", &f.issue]);
    assert_eq!(show["run"]["state"], "working");
    assert_eq!(show["agent"]["state"], "working");
    f.repo.ok(&["run", "reply", &f.issue, "use println"]);
    f.repo.ok(&["run", "keys", &f.issue, "enter"]);
    f.repo.ok(&["run", "nudge", &f.issue]);
    let log = fake(&f).log();
    assert!(log
        .iter()
        .any(|e| e.op == "prompt" && e.args["text"] == "use println"));
    assert!(log
        .iter()
        .any(|e| e.op == "send_keys" && e.args["keys"] == serde_json::json!(["enter"])));
    assert!(log
        .iter()
        .any(|e| e.op == "prompt" && e.args["text"].as_str().unwrap().contains("issue finish")));
    let (code, ecode, _) = f.repo.err(&["run", "show", "asf-9"]);
    assert_eq!((code, ecode.as_str()), (1, "not_found"));
}

#[test]
fn abort_releases_claim_and_keeps_worktree() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let res = f.repo.ok(&["run", "abort", &f.issue]);
    assert_eq!(res["state"], "aborted");
    assert!(store(&f).active_claims().unwrap().is_empty());
    assert_eq!(
        f.repo.ok(&["issue", "show", &f.issue])["issue"]["status"],
        "ready"
    );
    assert!(wt(&f).exists(), "worktree kept for inspection");
    let log = fake(&f).log();
    assert!(log
        .iter()
        .any(|e| e.op == "send_keys" && e.args["keys"].as_array().unwrap().iter().any(|k| k == "esc")));
    assert!(log.iter().any(|e| e.op == "close_workspace"));
    assert_eq!(active_run(&f).state, RunState::Aborted);
}

#[test]
fn watch_verifies_finished_run_and_enqueues_merge() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    // the worker: commits an in-scope change, writes the report, runs the finish ritual
    commit_in(&wt(&f), "src/greet.rs", "pub fn hello() {}\n");
    let report = wt(&f)
        .join(".factory")
        .join("runs")
        .join("asf-1")
        .join("report.md");
    std::fs::write(&report, "# done\n").unwrap();
    f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "finish",
        &f.issue,
        "--report",
        report.to_str().unwrap(),
    ]);
    fake(&f)
        .script(serde_json::json!({ "info": [{"state": "idle"}] }))
        .unwrap();

    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["checked"], 1);
    assert_eq!(res["transitions"][0]["to"], "succeeded", "{res}");
    let run = active_run(&f);
    assert_eq!(run.state, RunState::Succeeded);
    assert!(run.finished_at.is_some());
    let q = store(&f).merge_queue().unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].branch, "feat/asf-1");
    assert_eq!(q[0].state, MergeState::Queued);
    assert!(fake(&f).log().iter().any(|e| e.op == "notify"));
    // idempotent
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"].as_array().unwrap().len(), 0);
}

#[test]
fn watch_fails_run_with_out_of_scope_change_and_dirty_tree() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    commit_in(&wt(&f), "Cargo.toml", "[package]\nname = \"changed\"\n");
    std::fs::write(wt(&f).join("src/untracked.rs"), "").unwrap();
    let report = wt(&f)
        .join(".factory")
        .join("runs")
        .join("asf-1")
        .join("report.md");
    std::fs::write(&report, "# done\n").unwrap();
    f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "finish",
        &f.issue,
        "--report",
        report.to_str().unwrap(),
    ]);
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "failed", "{res}");
    let run = active_run(&f);
    assert_eq!(run.state, RunState::Failed);
    let reason = run.exit_reason.unwrap();
    assert!(
        reason.contains("Cargo.toml") && reason.contains("untracked.rs"),
        "{reason}"
    );
    let cs = store(&f).comments(&f.issue.parse().unwrap()).unwrap();
    assert!(cs
        .iter()
        .any(|c| c.kind == CommentType::Blocker && c.body.contains("Cargo.toml")));
    assert!(store(&f).merge_queue().unwrap().is_empty());
}

#[test]
fn watch_runs_gates_and_records_failure() {
    let f = setup();
    no_send_back(&f);
    let cfg = f.repo.path().join(".factory/config.toml");
    let mut s = std::fs::read_to_string(&cfg).unwrap();
    s.push_str("\n[[gate]]\nname = \"nope\"\ncmd = [\"python\", \"-c\", \"import sys; print('gate says no'); sys.exit(2)\"]\n");
    std::fs::write(&cfg, s).unwrap();
    f.repo.ok(&["run", "start", &f.issue]);
    commit_in(&wt(&f), "src/greet.rs", "");
    let report = wt(&f)
        .join(".factory")
        .join("runs")
        .join("asf-1")
        .join("report.md");
    std::fs::write(&report, "# done\n").unwrap();
    f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "finish",
        &f.issue,
        "--report",
        report.to_str().unwrap(),
    ]);
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "failed", "{res}");
    let reason = active_run(&f).exit_reason.unwrap();
    assert!(
        reason.contains("nope") && reason.contains("gate says no"),
        "{reason}"
    );
}

#[test]
fn watch_blocked_agent_posts_inbox_item_once_per_revision() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    fake(&f)
        .script(serde_json::json!({ "info": [{"state": "blocked"}, {"state": "blocked"}], "screen": "Allow Bash(rm -rf)? (y/n)" }))
        .unwrap();
    // the fake applies scripted info on each `info` call; both say blocked with the same revision bump
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "blocked", "{res}");
    let cs = store(&f).comments(&f.issue.parse().unwrap()).unwrap();
    let blockers: Vec<_> = cs.iter().filter(|c| c.kind == CommentType::Blocker).collect();
    assert_eq!(blockers.len(), 1);
    assert!(blockers[0].body.contains("rm -rf"), "{}", blockers[0].body);
    assert_eq!(active_run(&f).state, RunState::Blocked);
    f.repo.ok(&["run", "watch", "--once"]);
    let n = store(&f)
        .comments(&f.issue.parse().unwrap())
        .unwrap()
        .iter()
        .filter(|c| c.kind == CommentType::Blocker)
        .count();
    assert_eq!(
        n, 1,
        "no duplicate BLOCKER while the screen revision is unchanged"
    );
    // human answers via reply: the run goes back to working
    f.repo.ok(&["run", "reply", &f.issue, "y"]);
    assert_eq!(active_run(&f).state, RunState::Working);
}

// ---- SCOPE dialogs: the answer in the pane grants (or refuses) the scope -------------------------

const SCOPE_DIALOG: &str = "SCOPE: Cargo.toml because the greeting needs a new dependency\n \
     ❯ 1. Grant Cargo.toml\n   2. Refuse";

/// A started run whose worker posted the `SCOPE:` QUESTION for the record and now waits on the dialog
/// that `run watch` has quoted in a BLOCKER. Returns the QUESTION id.
fn scope_dialog_posted(f: &F, screen: &str) -> i64 {
    f.repo.ok(&["run", "start", &f.issue]);
    let q = f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "comment",
        &f.issue,
        "--type",
        "QUESTION",
        "--to",
        "human",
        "--body",
        "SCOPE: Cargo.toml because the greeting needs a new dependency",
    ]);
    fake(f)
        .script(serde_json::json!({ "info": [{"state": "blocked"}], "screen": screen }))
        .unwrap();
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "blocked", "{res}");
    assert_eq!(active_run(f).state, RunState::Blocked);
    q["id"].as_i64().unwrap()
}

fn file_scope(f: &F) -> serde_json::Value {
    f.repo.ok(&["issue", "show", &f.issue])["issue"]["file_scope"].clone()
}

fn keys_sent(f: &F) -> Vec<serde_json::Value> {
    fake(f)
        .log()
        .into_iter()
        .filter(|e| e.op == "send_keys")
        .map(|e| e.args["keys"].clone())
        .collect()
}

fn answers_to(f: &F, question: i64) -> Vec<Comment> {
    store(f)
        .comments(&f.issue.parse().unwrap())
        .unwrap()
        .into_iter()
        .filter(|c| c.kind == CommentType::Answer && c.reply_to == Some(question))
        .collect()
}

#[test]
fn answering_a_scope_dialog_with_the_grant_extends_the_scope_and_resolves_the_question() {
    let f = setup();
    let q = scope_dialog_posted(&f, SCOPE_DIALOG);
    assert_eq!(file_scope(&f), serde_json::json!(["src/**"]));

    f.repo.ok(&["run", "keys", &f.issue, "1"]);

    assert_eq!(file_scope(&f), serde_json::json!(["src/**", "Cargo.toml"]));
    let answers = answers_to(&f, q);
    assert_eq!(answers.len(), 1, "the QUESTION is answered once");
    assert_eq!(answers[0].body, "scope extended: Cargo.toml");
    assert_eq!(keys_sent(&f), vec![serde_json::json!(["1"])]);
    assert_eq!(active_run(&f).state, RunState::Working);
}

/// The same dialog with the cursor on the refusal (the human pressed Down in the overlay).
const SCOPE_DIALOG_CURSOR_ON_REFUSAL: &str =
    "SCOPE: Cargo.toml because the greeting needs a new dependency\n \
     \x20 1. Grant Cargo.toml\n ❯ 2. Refuse";

#[test]
fn confirming_a_scope_dialog_with_enter_on_the_grant_extends_the_scope() {
    let f = setup();
    let q = scope_dialog_posted(&f, SCOPE_DIALOG);

    f.repo.ok(&["run", "keys", &f.issue, "enter"]);

    assert_eq!(file_scope(&f), serde_json::json!(["src/**", "Cargo.toml"]));
    assert_eq!(answers_to(&f, q).len(), 1, "the QUESTION is answered once");
    assert_eq!(keys_sent(&f), vec![serde_json::json!(["enter"])]);
    assert_eq!(active_run(&f).state, RunState::Working);
}

/// The brief has the worker post the QUESTION first, so its Bash call (with the `SCOPE:` text) and a
/// numbered line of its own prose sit in the pane right above the dialog.
const SCOPE_DIALOG_BELOW_THE_RECORD: &str = "● Bash(klobuk issue comment klobuk-x --type QUESTION --body \"SCOPE: Cargo.toml because the greeting needs a new dependency\")\n  \
     Plan:\n  1. Ask for Cargo.toml\n  2. Wait for the answer\n \
     ☐ Scope\nSCOPE: Cargo.toml because the greeting needs a new dependency\n \
     ❯ 1. Grant Cargo.toml\n   2. Refuse";

#[test]
fn a_dialog_below_the_workers_own_record_of_the_question_still_grants() {
    let f = setup();
    let q = scope_dialog_posted(&f, SCOPE_DIALOG_BELOW_THE_RECORD);

    f.repo.ok(&["run", "keys", &f.issue, "1"]);

    assert_eq!(file_scope(&f), serde_json::json!(["src/**", "Cargo.toml"]));
    assert_eq!(answers_to(&f, q).len(), 1, "the QUESTION is answered once");
}

#[test]
fn enter_on_a_dialog_below_the_workers_own_record_of_the_question_grants_too() {
    let f = setup();
    let q = scope_dialog_posted(&f, SCOPE_DIALOG_BELOW_THE_RECORD);

    f.repo.ok(&["run", "keys", &f.issue, "enter"]);

    assert_eq!(file_scope(&f), serde_json::json!(["src/**", "Cargo.toml"]));
    assert_eq!(answers_to(&f, q).len(), 1);
}

#[test]
fn enter_is_judged_on_the_same_window_as_the_blocker_not_on_older_scrollback() {
    let f = setup();
    // 25 lines of older output above the dialog: an old SCOPE line and a numbered item of prose
    let old =
        "SCOPE: old.rs because earlier\n1. an older numbered item\n".to_string() + &"output\n".repeat(23);
    let q = scope_dialog_posted(&f, &format!("{old}{SCOPE_DIALOG}"));

    f.repo.ok(&["run", "keys", &f.issue, "enter"]);

    assert_eq!(file_scope(&f), serde_json::json!(["src/**", "Cargo.toml"]));
    assert_eq!(answers_to(&f, q).len(), 1);
}

#[test]
fn enter_with_the_cursor_on_the_refusal_only_sends_the_keys() {
    let f = setup();
    // the BLOCKER quoted the dialog with the cursor on option 1; the human then moved it down
    let q = scope_dialog_posted(&f, SCOPE_DIALOG);
    fake(&f)
        .script(serde_json::json!({ "screen": SCOPE_DIALOG_CURSOR_ON_REFUSAL }))
        .unwrap();

    f.repo.ok(&["run", "keys", &f.issue, "enter"]);

    assert_eq!(file_scope(&f), serde_json::json!(["src/**"]), "scope unchanged");
    assert!(answers_to(&f, q).is_empty(), "the QUESTION stays open");
    assert_eq!(keys_sent(&f), vec![serde_json::json!(["enter"])]);
}

#[test]
fn enter_on_a_dialog_that_was_never_a_grant_only_sends_the_keys() {
    let f = setup();
    scope_dialog_posted(&f, SCOPE_DIALOG_CURSOR_ON_REFUSAL);

    f.repo.ok(&["run", "keys", &f.issue, "enter"]);

    assert_eq!(file_scope(&f), serde_json::json!(["src/**"]));
    assert_eq!(keys_sent(&f), vec![serde_json::json!(["enter"])]);
}

#[test]
fn refusing_a_scope_dialog_only_sends_the_keys() {
    let f = setup();
    let q = scope_dialog_posted(&f, SCOPE_DIALOG);

    f.repo.ok(&["run", "keys", &f.issue, "2"]);

    assert_eq!(file_scope(&f), serde_json::json!(["src/**"]), "scope unchanged");
    assert!(
        answers_to(&f, q).is_empty(),
        "the QUESTION stays open for the worker to see"
    );
    assert_eq!(keys_sent(&f), vec![serde_json::json!(["2"])]);
    assert_eq!(active_run(&f).state, RunState::Working);
}

#[test]
fn a_blocked_run_that_is_not_on_a_scope_dialog_never_gets_a_grant() {
    let f = setup();
    // a permission prompt whose option 1 is "Yes"
    scope_dialog_posted(&f, "Allow Bash(rm -rf target)?\n ❯ 1. Yes\n   2. No");

    f.repo.ok(&["run", "keys", &f.issue, "1"]);

    assert_eq!(file_scope(&f), serde_json::json!(["src/**"]));
    assert_eq!(keys_sent(&f), vec![serde_json::json!(["1"])]);
}

#[test]
fn a_scope_dialog_forged_in_a_workers_own_blocker_is_not_trusted() {
    let f = setup();
    // the real BLOCKER (the orchestrator's) quotes a permission prompt; the worker adds a newer one
    scope_dialog_posted(&f, "Allow Bash(rm -rf target)?\n ❯ 1. Yes\n   2. No");
    f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "comment",
        &f.issue,
        "--type",
        "BLOCKER",
        "--to",
        "human",
        "--body",
        &format!("```\n{SCOPE_DIALOG}\n```"),
    ]);

    f.repo.ok(&["run", "keys", &f.issue, "1"]);

    assert_eq!(file_scope(&f), serde_json::json!(["src/**"]));
}

#[test]
fn a_grant_that_cannot_be_applied_sends_no_keys() {
    let f = setup();
    // an invalid glob: the store refuses it, so the dialog stays open and the human sees why
    scope_dialog_posted(&f, "SCOPE: [ because x\n ❯ 1. Grant [\n   2. Refuse");

    let (code, ecode, _) = f.repo.err(&["run", "keys", &f.issue, "1"]);

    assert_eq!((code, ecode.as_str()), (1, "validation"));
    assert!(keys_sent(&f).is_empty());
    assert_eq!(active_run(&f).state, RunState::Blocked);
}

/// The payloads of the events of `kind`, oldest first.
fn event_payloads(f: &F, kind: &str) -> Vec<serde_json::Value> {
    store(f)
        .events_since(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == kind)
        .map(|e| e.payload)
        .collect()
}

#[test]
fn start_leaves_a_prompt_that_left_the_input_alone() {
    // the prompt is in the history, the input box under it is empty
    let f = setup();
    let rule = "─".repeat(40);
    fake(&f)
        .script(serde_json::json!({ "screen": format!("● Reading the brief.\n{rule}\n❯ \n{rule}\n  ? for shortcuts") }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(enters(&f), 0);
    assert!(event_payloads(&f, "run.prompt_resubmitted").is_empty());
}

#[test]
fn start_presses_enter_again_for_a_prompt_left_in_the_input_while_the_agent_reads_working() {
    let f = setup();
    start_window(&f, 1_000);
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"unsent": true}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(enters(&f), 1);
    assert_eq!(count_op(&f, "prompt"), 1, "the prompt is never typed twice");
    assert_eq!(
        event_payloads(&f, "run.prompt_resubmitted"),
        [serde_json::json!({ "what": "start" })]
    );
    assert!(event_payloads(&f, "run.prompt_unsent").is_empty());
    assert!(no_blocker(&f));
}

#[test]
fn start_presses_no_key_for_an_input_box_that_clears_within_the_state_lag() {
    let f = setup();
    start_window(&f, 5_000);
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"unsent": true, "lag_ms": 1200}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(enters(&f), 0);
    assert!(event_payloads(&f, "run.prompt_resubmitted").is_empty());
}

#[test]
fn start_fails_when_the_prompt_never_leaves_the_input() {
    let f = setup();
    start_window(&f, 1_000);
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"unsent": true, "swallow_enter": 99}], "rows": 24 }))
        .unwrap();
    let (code, ecode, msg) = f.repo.err(&["run", "start", &f.issue]);
    assert_eq!((code, ecode.as_str()), (1, "blocked"), "{msg}");
    assert!(msg.contains("still in the input"), "{msg}");
    let comments = store(&f).comments(&f.issue.parse().unwrap()).unwrap();
    let blocker = comments.iter().find(|c| c.kind == CommentType::Blocker).unwrap();
    assert!(
        blocker.body.contains("❯ Start asf-1"),
        "the screen of the working agent is in the BLOCKER: {}",
        blocker.body
    );
    assert_eq!(enters(&f), 1, "one more Enter, not a burst");
    assert_eq!(event_payloads(&f, "run.prompt_resubmitted").len(), 1);
    assert_eq!(
        event_payloads(&f, "run.prompt_unsent"),
        [serde_json::json!({ "what": "start" })]
    );
    assert_eq!(active_run(&f).state, RunState::Blocked);
    assert!(!no_blocker(&f));
}

#[test]
fn a_screen_that_cannot_be_read_is_not_taken_for_a_confirmed_submit() {
    let f = setup();
    start_window(&f, 1_000);
    fake(&f)
        .script(serde_json::json!({
            "prompt": [{"unsent": true}],
            "read_visible": vec![serde_json::json!({"error": "no screen"}); 50]
        }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(enters(&f), 0, "nothing shows what an Enter would answer");
    let said = event_payloads(&f, "run.prompt_unconfirmed");
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0]["what"], "start");
    assert!(
        said[0]["error"].as_str().unwrap().contains("no screen"),
        "{said:?}"
    );
}

#[test]
fn a_screen_that_becomes_readable_within_the_state_lag_is_still_checked() {
    let f = setup();
    start_window(&f, 3_000);
    fake(&f)
        .script(serde_json::json!({
            "prompt": [{"unsent": true}],
            "read_visible": [{"error": "no screen"}, {"error": "no screen"}]
        }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(enters(&f), 1);
    assert!(event_payloads(&f, "run.prompt_unconfirmed").is_empty());
}

#[test]
fn a_reply_left_in_the_input_gets_a_second_enter() {
    let f = setup();
    start_window(&f, 1_000);
    f.repo.ok(&["run", "start", &f.issue]);
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"unsent": true}] }))
        .unwrap();
    f.repo.ok(&["run", "reply", &f.issue, "keep the old name"]);
    assert_eq!(enters(&f), 1);
    assert_eq!(
        event_payloads(&f, "run.prompt_resubmitted"),
        [serde_json::json!({ "what": "prompt" })]
    );
}

#[test]
fn a_reply_that_never_leaves_the_input_is_reported() {
    let f = setup();
    start_window(&f, 1_000);
    f.repo.ok(&["run", "start", &f.issue]);
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"unsent": true, "swallow_enter": 99}] }))
        .unwrap();
    let (code, ecode, msg) = f.repo.err(&["run", "reply", &f.issue, "keep the old name"]);
    assert_eq!((code, ecode.as_str()), (1, "blocked"), "{msg}");
    assert!(msg.contains("still in the input"), "{msg}");
    assert_eq!(
        event_payloads(&f, "run.prompt_unsent"),
        [serde_json::json!({ "what": "prompt" })]
    );
    assert_eq!(active_run(&f).state, RunState::Working);
}

#[test]
fn start_recovers_from_stalled_kickoff_by_pressing_enter() {
    let f = setup();
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"error": "stalled", "box": kickoff_box(&f)}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    let log = fake(&f).log();
    let i_prompt = log.iter().position(|e| e.op == "prompt").unwrap();
    let i_enter = log
        .iter()
        .position(|e| e.op == "send_keys" && e.args["keys"] == serde_json::json!(["enter"]))
        .unwrap();
    assert!(i_enter > i_prompt, "Enter is sent after the stalled prompt");
    assert_eq!(
        event_payloads(&f, "run.prompt_resubmitted"),
        [serde_json::json!({ "what": "start" })]
    );
    assert!(event_payloads(&f, "run.prompt_unsent").is_empty());
    assert_eq!(
        log.iter().filter(|e| e.op == "prompt").count(),
        1,
        "the prompt is not typed twice"
    );
}

fn enters(f: &F) -> usize {
    fake(f)
        .log()
        .iter()
        .filter(|e| e.op == "send_keys" && e.args["keys"] == serde_json::json!(["enter"]))
        .count()
}

/// Sets `[worker] start_timeout_ms`, the window every wait of the start flow uses.
fn start_window(f: &F, ms: u64) {
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    assert!(s.contains("auto_trust = true"), "config template changed");
    std::fs::write(
        &cfg,
        s.replace(
            "auto_trust = true",
            &format!(
                "start_timeout_ms = {ms}
auto_trust = true"
            ),
        ),
    )
    .unwrap();
}

/// `timeout_ms` of every `wait` call, in order.
fn wait_timeouts(f: &F) -> Vec<u64> {
    fake(f)
        .log()
        .iter()
        .filter(|e| e.op == "wait")
        .filter_map(|e| e.args["timeout_ms"].as_u64())
        .collect()
}

fn no_blocker(f: &F) -> bool {
    store(f)
        .comments(&f.issue.parse().unwrap())
        .unwrap()
        .iter()
        .all(|c| c.kind != CommentType::Blocker)
}

/// The input box still holding the start prompt of `f`'s issue, as the pane draws it.
fn kickoff_box(f: &F) -> String {
    let (id, rule) = (&f.issue, "─".repeat(72));
    format!("{rule}\n❯ Start {id}: read .factory/runs/{id}/brief.md and follow it.\n{rule}")
}

/// An input box with nothing in it: under the history it says the prompt was submitted.
fn empty_box() -> String {
    let rule = "─".repeat(72);
    format!("{rule}\n❯ \n{rule}")
}

#[test]
fn a_stalled_start_whose_prompt_left_the_input_waits_for_the_late_state_without_a_key() {
    // the submission worked and Herdr says `working` later than the first window: the start line
    // stands in the history, above an empty input box
    let f = setup();
    fake(&f)
        .script(serde_json::json!({
            "prompt": [{"error": "stalled", "lag_ms": 16_000}],
            "screen": empty_box()
        }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(enters(&f), 0);
    assert_eq!(wait_timeouts(&f), [15_000, 75_000]);
    for kind in ["run.prompt_resubmitted", "run.prompt_unsent"] {
        assert!(event_payloads(&f, kind).is_empty(), "{kind}");
    }
}

#[test]
fn a_stalled_start_whose_prompt_left_the_input_is_left_alone_when_the_state_never_follows() {
    let f = setup();
    start_window(&f, 1_000);
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"error": "stalled"}], "screen": empty_box() }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(enters(&f), 0);
    for kind in ["run.prompt_resubmitted", "run.prompt_unsent"] {
        assert!(event_payloads(&f, kind).is_empty(), "{kind}");
    }
    assert!(no_blocker(&f));
}

#[test]
fn a_stalled_start_on_a_screen_that_cannot_be_read_gets_no_key() {
    let f = setup();
    start_window(&f, 1_000);
    fake(&f)
        .script(serde_json::json!({
            "prompt": [{"error": "stalled"}],
            "read_visible": vec![serde_json::json!({"error": "no screen"}); 50]
        }))
        .unwrap();
    let (code, ecode, msg) = f.repo.err(&["run", "start", &f.issue]);
    assert_eq!((code, ecode.as_str()), (1, "blocked"), "{msg}");
    assert!(msg.contains("the screen could not be read"), "{msg}");
    assert_eq!(enters(&f), 0);
    assert!(event_payloads(&f, "run.prompt_unsent").is_empty());
}

#[test]
fn start_presses_one_extra_enter_after_waiting_the_whole_start_window() {
    // the prompt stalled and its Enter was lost: the box still holds the text
    let f = setup();
    start_window(&f, 4_321);
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"error": "stalled", "box": kickoff_box(&f)}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(enters(&f), 1);
    let log = fake(&f).log();
    let i_wait = log.iter().position(|e| e.op == "wait").expect("a wait first");
    let i_enter = log.iter().position(|e| e.op == "send_keys").unwrap();
    assert!(
        i_wait < i_enter,
        "the wait comes before the extra press: {:?}",
        ops(&f)
    );
    assert_eq!(
        wait_timeouts(&f)[0],
        4_321,
        "the wait is as long as the start window, not a few seconds"
    );
    assert_eq!(count_op(&f, "prompt"), 1, "the prompt is never typed twice");
    assert!(no_blocker(&f));
}

#[test]
fn start_succeeds_when_the_runtime_reports_working_late_after_the_prompts_own_submit() {
    // the asf-109 shape: the submission inside `agent prompt` worked, Herdr says so 1.5 s late
    // (live it was up to 90 s); pressing Enter would only land in an empty box
    let f = setup();
    start_window(&f, 5_000);
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"error": "stalled", "lag_ms": 1500}] }))
        .unwrap();
    let t = std::time::Instant::now();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert!(
        t.elapsed() >= std::time::Duration::from_millis(1_400),
        "it waited for the runtime"
    );
    assert_eq!(
        enters(&f),
        0,
        "no key while the first submission may still be landing"
    );
    assert_eq!(count_op(&f, "prompt"), 1);
    assert_eq!(count_op(&f, "close_workspace"), 0);
    assert!(no_blocker(&f));
}

#[test]
fn start_succeeds_when_the_extra_enter_is_reported_late_too() {
    let f = setup();
    start_window(&f, 5_000);
    fake(&f)
        .script(serde_json::json!({
            "prompt": [{"error": "stalled", "enter_lag_ms": 1500, "box": kickoff_box(&f)}]
        }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(enters(&f), 1, "one extra press, then it waits for the answer");
    assert_eq!(wait_timeouts(&f), [5_000, 5_000]);
    assert!(no_blocker(&f));
}

#[test]
fn start_does_not_trust_a_prompt_call_that_timed_out() {
    // `prompt` ended in `timeout` and the agent is still idle: the text was never submitted
    let f = setup();
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"error": "timeout", "box": kickoff_box(&f)}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(
        enters(&f),
        1,
        "an idle agent after the kick-off gets the submit key"
    );
    assert_eq!(count_op(&f, "prompt"), 1);
}

#[test]
fn start_blocks_when_the_kickoff_stays_unsent_after_the_extra_submit_key() {
    let f = setup();
    fake(&f)
        .script(serde_json::json!({
            "prompt": [{"error": "stalled", "swallow_enter": 99, "box": kickoff_box(&f)}]
        }))
        .unwrap();
    let (code, ecode, msg) = f.repo.err(&["run", "start", &f.issue]);
    assert_eq!((code, ecode.as_str()), (1, "blocked"), "{msg}");
    assert!(msg.contains("not submitted"), "{msg}");
    assert!(msg.contains("1 submit key press"), "{msg}");
    assert_eq!(
        enters(&f),
        1,
        "one extra submit key after a real wait, not a burst"
    );
    assert_eq!(
        wait_timeouts(&f),
        [15_000, 75_000],
        "a short first window, the key, then what is left of the 90 s start budget"
    );
    assert_eq!(count_op(&f, "prompt"), 1);
    for kind in ["run.prompt_resubmitted", "run.prompt_unsent"] {
        assert_eq!(
            event_payloads(&f, kind),
            [serde_json::json!({ "what": "start" })],
            "{kind}"
        );
    }
    assert_eq!(active_run(&f).state, RunState::Blocked);
    let cs = store(&f).comments(&f.issue.parse().unwrap()).unwrap();
    assert_eq!(
        cs.iter().filter(|c| c.kind == CommentType::Blocker).count(),
        1,
        "{cs:?}"
    );
}

#[test]
fn start_presses_the_submit_key_after_a_short_first_window_not_the_whole_budget() {
    // asf-164: the prompt was typed, the Enter lost, and the key came after the full 90 s or never
    let f = setup();
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"error": "timeout", "box": kickoff_box(&f)}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(
        enters(&f),
        1,
        "an idle pane with the kick-off in its input gets the key"
    );
    assert_eq!(
        wait_timeouts(&f)[0],
        15_000,
        "the first wait is the short window, not the 90 s start budget"
    );
    assert_eq!(count_op(&f, "prompt"), 1, "the prompt is never typed twice");
    assert!(no_blocker(&f));
}

#[test]
fn start_reports_a_kickoff_line_that_is_not_on_the_pane_as_the_reason_for_no_key() {
    // the line scrolled out of the 60 lines that are read: nothing proves there is text to submit
    let f = setup();
    let noise = "output line\n".repeat(100);
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"error": "stalled", "swallow_enter": 99}], "screen": noise }))
        .unwrap();
    let (code, ecode, msg) = f.repo.err(&["run", "start", &f.issue]);
    assert_eq!((code, ecode.as_str()), (1, "blocked"), "{msg}");
    assert!(msg.contains("0 submit key press"), "{msg}");
    assert!(msg.contains("kick-off line not found on the pane"), "{msg}");
    assert_eq!(enters(&f), 0, "no key without the line in the input box");
    assert_eq!(
        wait_timeouts(&f),
        [15_000, 75_000],
        "the first window ended without a key, the rest of the budget was still waited"
    );
}

#[test]
fn start_presses_the_submit_key_when_the_input_box_wrapped_the_kickoff_line() {
    // asf-164 suspect: the input box breaks the typed line mid-word and draws its border between the
    // halves, so the line is never found as one string; only the dense match (no whitespace, no
    // box-drawing characters) still sees it. The raw echo is scrolled out of the 60 lines read.
    let f = setup();
    let id = &f.issue;
    let kick = format!("Start {id}: read .factory/runs/{id}/brief.md and follow it.");
    // inside the first 40 characters that the probe compares, else the first half alone would match
    let cut = kick.find("factory").unwrap() + 3;
    let (head, tail) = kick.split_at(cut);
    let box_screen = format!(
        "{}\n╭{}╮\n│ > {head}{}│\n│   {tail}{}│\n╰{}╯",
        "output line\n".repeat(60).trim_end(),
        "─".repeat(70),
        " ".repeat(70 - 4 - head.len()),
        " ".repeat(70 - 4 - tail.len()),
        "─".repeat(70),
    );
    fake(&f)
        .script(serde_json::json!({ "prompt": [{"error": "stalled", "box": box_screen}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(enters(&f), 1, "the wrapped kick-off line is still found");
    assert!(no_blocker(&f));
}

#[test]
fn start_reports_an_agent_that_is_not_idle_as_the_reason_for_no_key() {
    let f = setup();
    fake(&f)
        .script(serde_json::json!({
            "prompt": [{"error": "stalled", "swallow_enter": 99, "box": kickoff_box(&f)}],
            "info": vec![serde_json::json!({"state": "unknown"}); 20]
        }))
        .unwrap();
    let (code, ecode, msg) = f.repo.err(&["run", "start", &f.issue]);
    assert_eq!((code, ecode.as_str()), (1, "blocked"), "{msg}");
    assert!(
        msg.contains("agent still unknown after 0 submit key press"),
        "{msg}"
    );
    assert!(msg.contains("state not idle"), "{msg}");
    assert_eq!(
        enters(&f),
        0,
        "Enter on a pane Herdr cannot classify could answer a dialog"
    );
}

#[test]
fn start_tolerates_a_startup_detection_timeout_when_the_agent_comes_up() {
    let f = setup();
    fake(&f)
        .script(serde_json::json!({ "start_agent": [{"error": "timeout"}], "info": [{"state": "idle"}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(
        fake(&f).log().iter().filter(|e| e.op == "start_agent").count(),
        1,
        "never restarted"
    );
}

// ---- start retry after a startup-detection timeout --------------------------------------------

/// Shrinks the startup window, so a timed-out start is judged after one `info` read instead of 90 s.
fn short_start_window(f: &F) {
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    assert!(s.contains("auto_trust = true"), "config template changed");
    std::fs::write(
        &cfg,
        s.replace("auto_trust = true", "start_timeout_ms = 1\nauto_trust = true"),
    )
    .unwrap();
}

fn count_op(f: &F, op: &str) -> usize {
    fake(f).log().iter().filter(|e| e.op == op).count()
}

fn start_retries(f: &F) -> Vec<Event> {
    store(f)
        .events_since(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "run.start_retry")
        .collect()
}

#[test]
fn start_timeout_with_an_idle_or_done_agent_continues_without_a_retry() {
    for state in ["idle", "done"] {
        let f = setup();
        short_start_window(&f);
        fake(&f)
            .script(serde_json::json!({ "start_agent": [{"error": "timeout"}], "info": [{"state": state}] }))
            .unwrap();
        let res = f.repo.ok(&["run", "start", &f.issue]);
        assert_eq!(res["run"]["state"], "working", "{state}: {res}");
        assert_eq!(count_op(&f, "start_agent"), 1, "{state}: never restarted");
        assert_eq!(count_op(&f, "open_workspace"), 1, "{state}: one workspace");
        assert_eq!(count_op(&f, "close_workspace"), 0, "{state}: nothing closed");
        assert!(start_retries(&f).is_empty(), "{state}: no retry recorded");
    }
}

#[test]
fn start_timeout_with_a_dead_pane_retries_once_on_a_fresh_workspace() {
    let f = setup();
    short_start_window(&f);
    // the first start times out and the agent never leaves `unknown`; the second start is unscripted (idle)
    fake(&f)
        .script(serde_json::json!({ "start_agent": [{"error": "timeout"}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(
        res["workspace_id"], "f:w2",
        "the run now lives in the new workspace"
    );
    assert_eq!(res["pane_id"], "f:p2");
    assert_eq!(res["run"]["workspace_id"], "f:w2");
    assert_eq!(res["run"]["pane_id"], "f:p2");

    let log = fake(&f).log();
    let pos = |op: &str, nth: usize| {
        log.iter()
            .enumerate()
            .filter(|(_, e)| e.op == op)
            .nth(nth)
            .map(|(i, _)| i)
            .unwrap_or_else(|| panic!("no {op} #{nth} in {:?}", ops(&f)))
    };
    assert_eq!(count_op(&f, "start_agent"), 2, "exactly one retry");
    assert_eq!(count_op(&f, "open_workspace"), 2);
    assert_eq!(count_op(&f, "close_workspace"), 1);
    assert_eq!(log[pos("close_workspace", 0)].args["workspace_id"], "f:w1");
    assert!(
        pos("start_agent", 0) < pos("close_workspace", 0)
            && pos("close_workspace", 0) < pos("open_workspace", 1)
            && pos("open_workspace", 1) < pos("start_agent", 1),
        "{:?}",
        ops(&f)
    );
    assert_eq!(log[pos("start_agent", 1)].args["pane_id"], "f:p2");
    let session = |i: usize| {
        let a = log[i].args["args"].as_array().unwrap();
        let k = a.iter().position(|x| x == "--session-id").unwrap();
        a[k + 1].as_str().unwrap().to_string()
    };
    assert_ne!(
        session(pos("start_agent", 0)),
        session(pos("start_agent", 1)),
        "a retry must not reuse the session id of the abandoned launch"
    );
    assert_eq!(
        res["run"]["claude_session_id"].as_str().unwrap(),
        session(pos("start_agent", 1))
    );

    let ev = start_retries(&f);
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(
        ev[0].issue_id.as_ref().map(|i| i.as_str()),
        Some(f.issue.as_str())
    );
    assert_eq!(ev[0].run_id.as_deref(), Some(active_run(&f).id.as_str()));
    let reason = ev[0].payload["reason"].as_str().expect("reason");
    assert!(
        reason.contains("timed out") && reason.contains("unknown"),
        "{reason}"
    );
    assert_eq!(store(&f).active_claims().unwrap().len(), 1);
}

#[test]
fn start_blocks_with_a_blocker_after_a_second_startup_failure() {
    let f = setup();
    short_start_window(&f);
    fake(&f)
        .script(serde_json::json!({ "start_agent": [{"error": "timeout"}, {"error": "timeout"}] }))
        .unwrap();
    let (code, ecode, msg) = f.repo.err(&["run", "start", &f.issue]);
    assert_eq!((code, ecode.as_str()), (1, "blocked"), "{msg}");
    assert!(msg.contains("asf-1") && msg.contains("timed out"), "{msg}");

    assert_eq!(count_op(&f, "start_agent"), 2, "one retry, not more");
    assert_eq!(start_retries(&f).len(), 1);
    let run = active_run(&f);
    assert_eq!(run.state, RunState::Blocked);
    assert_eq!(
        run.workspace_id.as_deref(),
        Some("f:w2"),
        "the second pane is kept for inspection"
    );
    assert_eq!(
        count_op(&f, "close_workspace"),
        1,
        "only the abandoned first workspace is closed"
    );
    assert_eq!(store(&f).active_claims().unwrap().len(), 1, "claim kept");
    let cs = store(&f).comments(&f.issue.parse().unwrap()).unwrap();
    let blockers: Vec<_> = cs.iter().filter(|c| c.kind == CommentType::Blocker).collect();
    assert_eq!(blockers.len(), 1, "{cs:?}");
    assert_eq!(blockers[0].to_lane, "human");
    assert!(
        blockers[0].body.contains("could not start"),
        "{}",
        blockers[0].body
    );
}

#[test]
fn a_start_that_fails_for_another_reason_is_not_retried() {
    let f = setup();
    short_start_window(&f);
    fake(&f)
        .script(serde_json::json!({ "start_agent": [{"error": "not_ready"}], "screen": "Please log in: run /login" }))
        .unwrap();
    let (code, ecode, _) = f.repo.err(&["run", "start", &f.issue]);
    assert_eq!((code, ecode.as_str()), (1, "blocked"));
    assert_eq!(count_op(&f, "start_agent"), 1);
    assert_eq!(count_op(&f, "close_workspace"), 0);
    assert!(start_retries(&f).is_empty());
}

// ---- a pane whose shell is not ready yet ----------------------------------------------------------

#[test]
fn start_polls_a_pane_that_is_not_an_available_shell_yet() {
    // 2026-11-08: `agent start` right after `workspace create` answered agent_pane_busy under load
    let f = setup();
    start_window(&f, 5_000);
    fake(&f)
        .script(serde_json::json!({ "start_agent": [{"error": "pane_busy"}, {"error": "pane_busy"}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(res["run"]["state"], "working", "{res}");
    assert_eq!(count_op(&f, "start_agent"), 3, "two refusals, then the start");
    assert_eq!(count_op(&f, "open_workspace"), 1, "same workspace, no new pane");
    assert_eq!(count_op(&f, "close_workspace"), 0);
    assert!(no_blocker(&f));
}

#[test]
fn start_blocks_when_the_pane_never_becomes_a_shell() {
    let f = setup();
    start_window(&f, 1_200);
    fake(&f)
        .script(serde_json::json!({ "start_agent": vec![serde_json::json!({"error": "pane_busy"}); 60] }))
        .unwrap();
    let (code, ecode, msg) = f.repo.err(&["run", "start", &f.issue]);
    assert_eq!((code, ecode.as_str()), (1, "blocked"), "{msg}");
    assert!(msg.contains("agent_pane_busy"), "{msg}");
    let tries = count_op(&f, "start_agent");
    assert!(
        (2..=6).contains(&tries),
        "polled for a bounded time, not once and not forever: {tries}"
    );
    assert_eq!(active_run(&f).state, RunState::Blocked);
}

// ---- `klobuk run verify`-------------------------------------------------------------------------

/// A failed gate in the worker's verification goes back to the idle worker while `gate.max_rounds`
/// allows it (tested in `cli_merge.rs`). The tests that call this are about the BLOCKER and the failed
/// run that follow when the worker is not sent back, so they switch the send-back off.
fn no_send_back(f: &F) {
    f.repo.set_config("gate.max_rounds", "0");
}

/// Adds a gate that passes only once `src/fixed.rs` exists in the worktree.
fn add_fixed_file_gate(f: &F) {
    no_send_back(f);
    let cfg = f.repo.path().join(".factory/config.toml");
    let mut s = std::fs::read_to_string(&cfg).unwrap();
    s.push_str(
        "\n[[gate]]\nname = \"needs-fix\"\ncmd = [\"python\", \"-c\", \"import os, sys; print('fix missing'); sys.exit(0 if os.path.exists('src/fixed.rs') else 2)\"]\n",
    );
    std::fs::write(&cfg, s).unwrap();
}

/// The worker's side: commit an in-scope change, write the report, run `issue finish`.
fn worker_finishes(f: &F) {
    commit_in(&wt(f), "src/greet.rs", "pub fn hello() {}\n");
    let report = wt(f)
        .join(".factory")
        .join("runs")
        .join(&f.issue)
        .join("report.md");
    std::fs::write(&report, "# done\n").unwrap();
    f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "finish",
        &f.issue,
        "--report",
        report.to_str().unwrap(),
    ]);
}

fn blockers(f: &F) -> usize {
    store(f)
        .comments(&f.issue.parse().unwrap())
        .unwrap()
        .iter()
        .filter(|c| c.kind == CommentType::Blocker)
        .count()
}

#[test]
fn verify_succeeds_after_a_failed_gate_is_fixed_and_enqueues_the_branch() {
    let f = setup();
    add_fixed_file_gate(&f);
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "failed", "{res}");
    assert!(active_run(&f).exit_reason.unwrap().contains("needs-fix"));
    assert!(store(&f).merge_queue().unwrap().is_empty());

    // still broken: verify fails again, the run stays failed and a new BLOCKER is posted
    let res = f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(
        (res["from"].as_str(), res["to"].as_str()),
        (Some("failed"), Some("failed")),
        "{res}"
    );
    assert_eq!(active_run(&f).state, RunState::Failed);
    assert!(active_run(&f).exit_reason.unwrap().contains("fix missing"));
    assert_eq!(blockers(&f), 2);
    assert!(store(&f).merge_queue().unwrap().is_empty());

    // fix it, verify again
    commit_in(&wt(&f), "src/fixed.rs", "\n");
    let res = f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(res["from"], "failed", "{res}");
    assert_eq!(res["to"], "succeeded", "{res}");
    let run = active_run(&f);
    assert_eq!(run.state, RunState::Succeeded);
    assert_eq!(run.exit_reason.as_deref(), Some("verified"));
    let q = store(&f).merge_queue().unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].branch, "feat/asf-1");
    assert_eq!(q[0].state, MergeState::Queued);
    assert_eq!(blockers(&f), 2, "no BLOCKER on success");
}

#[test]
fn the_verification_blocker_keeps_the_line_that_says_why_a_long_output_stopped() {
    let f = setup();
    no_send_back(&f);
    let cfg = f.repo.path().join(".factory/config.toml");
    let mut s = std::fs::read_to_string(&cfg).unwrap();
    s.push_str("\n[[gate]]\nname = \"slow\"\ncmd = [\"python\", \"-c\", \"import sys; print('[klobuk] gate `slow` killed: timeout after 9s'); [print('    failed_', i) for i in range(20)]; sys.exit(2)\"]\n");
    std::fs::write(&cfg, s).unwrap();
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    f.repo.ok(&["run", "watch", "--once"]);

    let comments = store(&f).comments(&f.issue.parse().unwrap()).unwrap();
    let body = &comments
        .iter()
        .find(|c| c.kind == CommentType::Blocker)
        .expect("a BLOCKER")
        .body;
    assert!(
        body.contains("[klobuk] gate `slow` killed: timeout after 9s"),
        "{body}"
    );
    assert!(body.contains("failed_ 19"), "{body}");
}

#[test]
fn every_verification_is_recorded_red_and_green_with_its_attempt() {
    let f = setup();
    add_fixed_file_gate(&f);
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    f.repo.ok(&["run", "watch", "--once"]);
    commit_in(&wt(&f), "src/fixed.rs", "\n");
    f.repo.ok(&["run", "verify", &f.issue]);

    let records = store(&f).validations(Some(&f.issue.parse().unwrap())).unwrap();
    let got: Vec<(ValidationKind, i64, bool)> = records.iter().map(|v| (v.kind, v.attempt, v.ok)).collect();
    assert_eq!(
        got,
        [
            (ValidationKind::Verify, 2, true),
            (ValidationKind::Verify, 1, false)
        ]
    );
    let red = &records[1];
    assert!(red.note.as_deref().unwrap().starts_with("gate `"), "{red:?}");
    assert!(red.head.is_some() && !red.gates.is_empty(), "{red:?}");
}

#[test]
fn verify_ignores_the_stored_base_sha_when_the_branch_was_rebased_onto_a_moved_main() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    commit_in(f.repo.path(), "README.md", "# moved on\n");
    commit_in(f.repo.path(), "docs/notes.txt", "also moved\n");
    git(&wt(&f), &["rebase", "main"]);
    worker_finishes(&f);

    let res = f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(res["to"], "succeeded", "{res}");
    assert!(
        res["detail"].as_str().unwrap().starts_with("1 files"),
        "only src/greet.rs is the worker's: {res}"
    );
    assert_eq!(active_run(&f).exit_reason.as_deref(), Some("verified"));
}

#[test]
fn verify_accepts_a_finishing_run_without_waiting_for_watch() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    assert_eq!(active_run(&f).state, RunState::Finishing);
    let res = f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(res["to"], "succeeded", "{res}");
    assert_eq!(store(&f).merge_queue().unwrap().len(), 1);
}

#[test]
fn verify_without_a_run_is_a_conflict() {
    let f = setup();
    let (code, ecode, msg) = f.repo.err(&["run", "verify", &f.issue]);
    assert_eq!((code, ecode.as_str()), (3, "conflict"));
    assert_eq!(msg, "no run to verify");
}

#[test]
fn verify_of_a_succeeded_run_is_a_conflict() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    f.repo.ok(&["run", "verify", &f.issue]);
    let (code, ecode, msg) = f.repo.err(&["run", "verify", &f.issue]);
    assert_eq!((code, ecode.as_str()), (3, "conflict"));
    assert_eq!(msg, "already verified and queued");
    assert_eq!(store(&f).merge_queue().unwrap().len(), 1);
}

#[test]
fn verify_while_the_worker_is_active_is_a_conflict() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    for state in [RunState::Starting, RunState::Working, RunState::Blocked] {
        store(&f)
            .update_run(
                &active_run(&f).id,
                &RunPatch {
                    state: Some(state),
                    ..RunPatch::default()
                },
            )
            .unwrap();
        let (code, ecode, msg) = f.repo.err(&["run", "verify", &f.issue]);
        assert_eq!((code, ecode.as_str()), (3, "conflict"), "{state}");
        assert_eq!(
            msg, "worker still active; wait for `klobuk issue finish` or `klobuk run abort`",
            "{state}"
        );
        assert_eq!(active_run(&f).state, state, "refusal changes nothing");
    }
}

#[test]
fn verify_of_an_aborted_run_is_a_conflict() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    f.repo.ok(&["run", "abort", &f.issue]);
    let (code, ecode, msg) = f.repo.err(&["run", "verify", &f.issue]);
    assert_eq!((code, ecode.as_str()), (3, "conflict"));
    assert_eq!(msg, "run was aborted; dispatch again");
}

#[test]
fn verify_is_refused_inside_a_worker_run() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let out = f
        .repo
        .klobuk()
        .env("KLOBUK_RUN", "01RUN")
        .args(["run", "verify", &f.issue, "--json"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["error"]["code"], "forbidden", "{v}");
    assert_eq!(active_run(&f).state, RunState::Finishing, "nothing was verified");
}

// ---- report verification ----------------------------------------------------------------------

/// Like `worker_finishes`, but with the given report text.
fn worker_finishes_with(f: &F, report_text: &str) {
    commit_in(&wt(f), "src/greet.rs", "pub fn hello() {}\n");
    let report = wt(f)
        .join(".factory")
        .join("runs")
        .join(&f.issue)
        .join("report.md");
    std::fs::write(&report, report_text).unwrap();
    f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "finish",
        &f.issue,
        "--report",
        report.to_str().unwrap(),
    ]);
}

fn issue_status(f: &F) -> String {
    f.repo.ok(&["issue", "show", &f.issue])["issue"]["status"]
        .as_str()
        .unwrap()
        .to_string()
}

fn archived_report(f: &F) -> PathBuf {
    f.repo
        .path()
        .join(".factory")
        .join("runs")
        .join(active_run(f).id)
        .join("report.md")
}

#[test]
fn clean_report_sets_validating_and_archives_report_under_the_run_id() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes_with(&f, "# done\n\n## Open questions\n\nNone.\n");
    let res = f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(res["to"], "succeeded", "{res}");
    assert_eq!(issue_status(&f), "validating");
    assert_eq!(
        std::fs::read_to_string(archived_report(&f)).unwrap(),
        "# done\n\n## Open questions\n\nNone.\n",
        "report.md is copied to <root>/.factory/runs/<run-id>/"
    );
    assert_eq!(blockers(&f), 0);
}

#[test]
fn report_with_open_questions_fails_verification_and_blocks_the_issue() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes_with(&f, "# done\n\n## OPEN QUESTIONS\n\n- should hello() print?\n");
    let res = f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(res["to"], "failed", "{res}");
    assert_eq!(issue_status(&f), "blocked");
    assert_eq!(active_run(&f).state, RunState::Failed);
    let cs = store(&f).comments(&f.issue.parse().unwrap()).unwrap();
    let b = cs
        .iter()
        .find(|c| c.kind == CommentType::Blocker && c.body.to_lowercase().contains("open questions"))
        .expect("BLOCKER naming the open questions");
    assert_eq!(b.to_lane, "human");
    assert!(store(&f).merge_queue().unwrap().is_empty());
    assert_eq!(
        std::fs::read_to_string(archived_report(&f)).unwrap(),
        "# done\n\n## OPEN QUESTIONS\n\n- should hello() print?\n",
        "the report is archived first, even when verification fails"
    );
}

#[test]
fn empty_open_questions_heading_is_not_a_problem() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes_with(&f, "# done\n\n## Open questions\n\n## Notes\n\nfine\n");
    let res = f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(res["to"], "succeeded", "{res}");
    assert_eq!(issue_status(&f), "validating");
}

#[test]
fn failed_gate_also_blocks_the_issue_and_archives_the_report() {
    let f = setup();
    add_fixed_file_gate(&f);
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "failed", "{res}");
    assert_eq!(issue_status(&f), "blocked");
    assert!(archived_report(&f).is_file());
}

// ---- watch re-verification, verify-stage gates, queue reuse -----------------------------------

/// The worker's second `issue finish` after a failed verification: commit the fix, finish again.
fn worker_refinishes(f: &F) {
    commit_in(&wt(f), "src/fixed.rs", "\n");
    let report = wt(f)
        .join(".factory")
        .join("runs")
        .join(&f.issue)
        .join("report.md");
    f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "finish",
        &f.issue,
        "--report",
        report.to_str().unwrap(),
    ]);
}

#[test]
fn watch_reverifies_a_failed_run_once_the_worker_finishes_again() {
    let f = setup();
    add_fixed_file_gate(&f);
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "failed", "{res}");
    assert_eq!(issue_status(&f), "blocked");

    // blocked and no new STATUS: nothing to do
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"].as_array().unwrap().len(), 0, "{res}");

    // in-review, but the only STATUS is older than (or as old as) the failure: no loop
    store(&f)
        .set_status(&f.issue.parse().unwrap(), Status::InReview, "human")
        .unwrap();
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"].as_array().unwrap().len(), 0, "{res}");
    assert_eq!(active_run(&f).state, RunState::Failed);

    // timestamps have one-second resolution: let the second STATUS land in a later second
    std::thread::sleep(std::time::Duration::from_millis(1200));
    worker_refinishes(&f);
    assert_eq!(
        active_run(&f).state,
        RunState::Failed,
        "finish does not touch a failed run"
    );

    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(
        (
            res["transitions"][0]["from"].as_str(),
            res["transitions"][0]["to"].as_str()
        ),
        (Some("failed"), Some("succeeded")),
        "{res}"
    );
    assert_eq!(active_run(&f).state, RunState::Succeeded);
    assert_eq!(issue_status(&f), "validating");
    assert_eq!(store(&f).merge_queue().unwrap().len(), 1);

    // idempotent
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"].as_array().unwrap().len(), 0, "{res}");
}

#[test]
fn verification_runs_only_the_gates_whose_when_includes_verify() {
    let f = setup();
    let log = f.repo.path().join("gate-log.txt");
    let cfg = f.repo.path().join(".factory/config.toml");
    let mut s = std::fs::read_to_string(&cfg).unwrap();
    // `v` records that it ran; `m` (merge stage only) would fail the run if verification ran it
    s.push_str(&format!(
        "\n[[gate]]\nname = \"v\"\nwhen = [\"verify\"]\ncmd = ['python', '-c', 'import sys; open(sys.argv[1], \"a\").write(\"v;\")', '{}']\n",
        log.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/")
    ));
    s.push_str(
        "\n[[gate]]\nname = \"m\"\nwhen = [\"merge\"]\ncmd = ['python', '-c', 'import sys; sys.exit(2)']\n",
    );
    std::fs::write(&cfg, s).unwrap();
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "succeeded", "{res}");
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "v;");
}

#[test]
fn verification_reuses_a_branch_that_is_already_in_the_merge_queue() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let run = active_run(&f);
    let queued = store(&f)
        .enqueue_merge(&f.issue.parse().unwrap(), Some(&run.id), &run.branch)
        .unwrap();

    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "succeeded", "{res}");
    assert_eq!(active_run(&f).state, RunState::Succeeded);
    let q = store(&f).merge_queue().unwrap();
    assert_eq!(q.len(), 1, "no second item");
    assert_eq!(q[0].id, queued.id, "the existing item is reused");
    assert_eq!(q[0].state, MergeState::Queued);
    assert_eq!(issue_status(&f), "validating");
}

// ---- capacity: worker slots count active runs, claims only block scopes ---------------------------

fn plan_reasons(plan: &serde_json::Value) -> Vec<(String, String)> {
    plan["deferred"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["issue"].as_str().unwrap().to_string(),
                d["reason"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn plan_counts_active_worker_runs_not_held_claims_and_shows_both_limits() {
    let f = setup();
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("max_parallel = 3 ", "max_parallel = 1 ");
    std::fs::write(&cfg, s).unwrap();
    let clash = f
        .repo
        .create_issue("clashes with asf-1", &["--ready", "--scope", "src/**"]);
    let apart = f
        .repo
        .create_issue("touches other files", &["--ready", "--scope", "docs/x.md"]);

    // a working run takes the only worker slot: the disjoint issue waits for a slot, the other one for the scope
    f.repo.ok(&["run", "start", &f.issue]);
    let plan = f.repo.ok(&["run", "plan"]);
    assert_eq!(
        (plan["capacity"].as_u64(), plan["running"].as_u64()),
        (Some(1), Some(1))
    );
    assert_eq!(
        (
            plan["review_capacity"].as_u64(),
            plan["reviewers_running"].as_u64()
        ),
        (Some(2), Some(0))
    );
    assert!(plan["slots"].as_array().unwrap().is_empty(), "{plan}");
    assert_eq!(
        plan_reasons(&plan),
        [
            (clash.clone(), "scope_conflict".to_string()),
            (apart.clone(), "slots_full".to_string())
        ]
    );
    let text =
        String::from_utf8_lossy(&f.repo.klobuk().args(["run", "plan"]).output().unwrap().stdout).to_string();
    assert!(
        text.contains("workers 1/1 running, reviewers 0/2 running"),
        "{text}"
    );

    // the worker finishes and is verified: the issue waits in validating and keeps its claim,
    // but no run is active any more, so the slot is free while the scope stays taken
    worker_finishes(&f);
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "succeeded", "{res}");
    assert_eq!(issue_status(&f), "validating");
    assert_eq!(store(&f).active_claims().unwrap().len(), 1, "the claim is held");
    let plan = f.repo.ok(&["run", "plan"]);
    assert_eq!(plan["running"], 0, "{plan}");
    let slots: Vec<&str> = plan["slots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["issue"].as_str().unwrap())
        .collect();
    assert_eq!(slots, [apart.as_str()], "{plan}");
    assert_eq!(plan_reasons(&plan), [(clash, "scope_conflict".to_string())]);
    assert_eq!(plan["deferred"][0]["detail"], f.issue.as_str());
    let text =
        String::from_utf8_lossy(&f.repo.klobuk().args(["run", "plan"]).output().unwrap().stdout).to_string();
    assert!(text.contains("workers 0/1 running"), "{text}");
}

#[test]
fn a_run_env_alone_pins_the_lane_to_the_run_issue() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let run = active_run(&f).id;
    let say = |lane: &str| {
        let out = f
            .repo
            .klobuk()
            .env("KLOBUK_RUN", &run)
            .args([
                "--lane", lane, "issue", "comment", &f.issue, "--type", "FYI", "--body", "n", "--json",
            ])
            .output()
            .unwrap();
        (
            serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap(),
            out.status.code(),
        )
    };
    let (v, code) = say("human");
    assert_eq!(
        (code, v["error"]["code"].as_str()),
        (Some(2), Some("usage")),
        "{v}"
    );
    let (v, code) = say(&f.issue);
    assert_eq!(code, Some(0), "{v}");
}

// ---- klobuk run budget / run reply --budget (asf-140) ----

/// `klobuk hook <event>` as the worker's Claude Code would call it: from the worktree, `KLOBUK_RUN` set.
fn hook_call(f: &F, event: &str, stdin: &serde_json::Value) -> String {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(env!("CARGO_BIN_EXE_klobuk"))
        .args(["hook", event])
        .current_dir(wt(f))
        .env_remove("KLOBUK_ISSUE")
        .env("KLOBUK_RUN", active_run(f).id)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Whether the pre-tool hook lets the worker edit `src/ok.rs`.
fn edit_allowed(f: &F) -> bool {
    let payload = serde_json::json!({
        "session_id": "s", "transcript_path": "C:/x.jsonl", "hook_event_name": "PreToolUse",
        "tool_name": "Edit", "tool_use_id": "t",
        "tool_input": { "file_path": wt(f).join("src").join("ok.rs").to_string_lossy(), "content": "x" }
    });
    !hook_call(f, "pre-tool", &payload).contains("deny")
}

fn status_line(f: &F, cost: f64) -> String {
    let payload = serde_json::json!({
        "session_id": "s", "transcript_path": "C:/x.jsonl",
        "cost": { "total_cost_usd": cost, "total_duration_ms": 1000 },
        "context_window": { "total_input_tokens": 1, "total_output_tokens": 1 }
    });
    hook_call(f, "status", &payload)
}

fn patch_run(f: &F, p: RunPatch) {
    store(f).update_run(&active_run(f).id, &p).unwrap();
}

fn budget_events(f: &F) -> Vec<serde_json::Value> {
    store(f)
        .events_since(0, 1000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "run.budget_raised")
        .map(|e| e.payload)
        .collect()
}

#[test]
fn budget_raises_the_latest_run_writes_the_event_and_prints_old_to_new() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    patch_run(
        &f,
        RunPatch {
            cost_usd: Some(3.0),
            ..RunPatch::default()
        },
    );
    let res = f.repo.ok(&["run", "budget", &f.issue, "14"]);
    assert_eq!(
        (res["old"].as_f64(), res["new"].as_f64()),
        (Some(5.0), Some(14.0))
    );
    assert_eq!(active_run(&f).budget_usd, Some(14.0));
    let events = budget_events(&f);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        (events[0]["old"].as_f64(), events[0]["new"].as_f64()),
        (Some(5.0), Some(14.0))
    );
    let text = f
        .repo
        .klobuk()
        .args(["run", "budget", &f.issue, "14.5"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(text.contains("$14.00 -> $14.50"), "{text}");
}

#[test]
fn budget_below_the_cost_or_not_a_number_is_refused_with_exit_2() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    patch_run(
        &f,
        RunPatch {
            cost_usd: Some(3.0),
            ..RunPatch::default()
        },
    );
    let (code, ecode, msg) = f.repo.err(&["run", "budget", &f.issue, "2.5"]);
    assert_eq!((code, ecode.as_str()), (2, "usage"), "{msg}");
    assert!(msg.contains("$3.00"), "{msg}");
    let (code, ecode, _) = f.repo.err(&["run", "budget", &f.issue, "nan"]);
    assert_eq!((code, ecode.as_str()), (2, "usage"));
    assert_eq!(
        active_run(&f).budget_usd,
        Some(5.0),
        "a refused value changes nothing"
    );
    assert!(budget_events(&f).is_empty());
    // the cost itself is allowed: the hook trips only above the budget
    f.repo.ok(&["run", "budget", &f.issue, "3"]);
    let (code, ecode, _) = f.repo.err(&["run", "budget", "asf-9", "9"]);
    assert_eq!((code, ecode.as_str()), (1, "not_found"));
}

#[test]
fn raising_an_over_budget_run_sets_it_working_clears_the_reason_and_lets_the_hook_allow_edits() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    assert!(edit_allowed(&f));
    // the statusline trips the budget: BLOCKER, state, denied edits
    assert!(status_line(&f, 6.0).contains("OVER BUDGET"));
    let run = active_run(&f);
    assert_eq!(run.state, RunState::OverBudget);
    assert!(run.exit_reason.is_some());
    let blocker = store(&f)
        .comments(&f.issue.parse().unwrap())
        .unwrap()
        .into_iter()
        .find(|c| c.kind == CommentType::Blocker)
        .unwrap();
    assert!(
        blocker
            .body
            .contains(&format!("klobuk run budget {} <usd>", f.issue))
            && blocker
                .body
                .contains(&format!("klobuk run reply --budget <usd> {}", f.issue)),
        "{}",
        blocker.body
    );
    assert!(!edit_allowed(&f));

    let res = f.repo.ok(&["run", "budget", &f.issue, "14"]);
    assert_eq!(
        (res["state_before"].as_str(), res["state"].as_str()),
        (Some("over_budget"), Some("working"))
    );
    let run = active_run(&f);
    assert_eq!((run.state, run.exit_reason.clone()), (RunState::Working, None));
    assert!(edit_allowed(&f), "the next hook call sees the new limit");
    // the next status line is under the new budget: no second BLOCKER, still working
    assert!(!status_line(&f, 6.5).contains("OVER BUDGET"));
    let blockers = store(&f)
        .comments(&f.issue.parse().unwrap())
        .unwrap()
        .into_iter()
        .filter(|c| c.kind == CommentType::Blocker)
        .count();
    assert_eq!(blockers, 1);
    assert_eq!(active_run(&f).state, RunState::Working);
}

#[test]
fn the_hook_compares_cost_with_the_budget_and_not_the_stored_state() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    // a run left in over_budget although the cost is back under the budget (an operator edited the row)
    patch_run(
        &f,
        RunPatch {
            state: Some(RunState::OverBudget),
            cost_usd: Some(1.0),
            ..RunPatch::default()
        },
    );
    assert!(edit_allowed(&f));
    // the other way round: state working, cost above the budget
    patch_run(
        &f,
        RunPatch {
            state: Some(RunState::Working),
            cost_usd: Some(5.5),
            ..RunPatch::default()
        },
    );
    assert!(!edit_allowed(&f));
}

#[test]
fn a_run_stopped_by_the_tool_call_cap_stays_denied() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    patch_run(
        &f,
        RunPatch {
            state: Some(RunState::OverBudget),
            tool_calls: Some(100_000),
            ..RunPatch::default()
        },
    );
    assert!(!edit_allowed(&f));
}

#[test]
fn raising_the_budget_of_a_cap_tripped_run_keeps_it_over_budget_and_adds_no_second_blocker() {
    let f = setup();
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    assert!(
        s.contains("max_tool_calls = 1000"),
        "config template lacks the cap"
    );
    std::fs::write(&cfg, s.replace("max_tool_calls = 1000", "max_tool_calls = 2")).unwrap();
    f.repo.ok(&["run", "start", &f.issue]);
    let post_tool = serde_json::json!({
        "session_id": "s", "transcript_path": "C:/x.jsonl", "hook_event_name": "PostToolUse",
        "tool_name": "Bash", "tool_input": {"command": "ls"}, "tool_response": {"stdout": ""},
        "tool_use_id": "t", "duration_ms": 1
    });
    for _ in 0..3 {
        hook_call(&f, "post-tool", &post_tool);
    }
    let blockers = |f: &F| {
        store(f)
            .comments(&f.issue.parse().unwrap())
            .unwrap()
            .into_iter()
            .filter(|c| c.kind == CommentType::Blocker)
            .count()
    };
    assert_eq!(active_run(&f).state, RunState::OverBudget);
    assert_eq!(blockers(&f), 1);
    assert!(!edit_allowed(&f));

    // the budget is not what stopped it: the run stays stopped and the answer says so
    let out = f
        .repo
        .klobuk()
        .args(["run", "budget", &f.issue, "14"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("still over_budget"), "{text}");
    assert!(!text.contains("over_budget -> working"), "{text}");
    let run = active_run(&f);
    assert_eq!((run.state, run.budget_usd), (RunState::OverBudget, Some(14.0)));
    assert!(run
        .exit_reason
        .as_deref()
        .is_some_and(|r| r.contains("max_tool_calls")));
    assert!(
        !edit_allowed(&f),
        "the cap still holds after the budget is raised"
    );
    hook_call(&f, "post-tool", &post_tool);
    assert_eq!(blockers(&f), 1, "no second BLOCKER");
    assert_eq!(budget_events(&f).len(), 1);
}

#[test]
fn reply_with_budget_raises_and_sends_in_one_step() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    status_line(&f, 6.0);
    assert_eq!(active_run(&f).state, RunState::OverBudget);
    assert!(!edit_allowed(&f));
    f.repo.ok(&[
        "run",
        "reply",
        "--budget",
        "14",
        &f.issue,
        "carry on with the review fixes",
    ]);
    let run = active_run(&f);
    assert_eq!((run.state, run.budget_usd), (RunState::Working, Some(14.0)));
    assert!(fake(&f)
        .log()
        .iter()
        .any(|e| e.op == "prompt" && e.args["text"] == "carry on with the review fixes"));
    assert!(edit_allowed(&f));
    assert_eq!(budget_events(&f).len(), 1);
    // a refused amount sends nothing
    let sent = fake(&f).log().iter().filter(|e| e.op == "prompt").count();
    let (code, ecode, _) = f
        .repo
        .err(&["run", "reply", "--budget", "1", &f.issue, "never sent"]);
    assert_eq!((code, ecode.as_str()), (2, "usage"));
    assert_eq!(fake(&f).log().iter().filter(|e| e.op == "prompt").count(), sent);
}

// ---- a turn that ends on an API or network error is sent again (asf-158) ----

const API_ERROR_LINE: &str = "API Error: Can't reach the API server — check your internet or DNS (ENOTFOUND)";

/// The pane Claude Code leaves after a turn that died on `error`: the echoed prompt, the error and the
/// input box with `input` in it.
fn pane_after(error: &str, input: &str) -> String {
    format!(
        "> Start asf-1: read .factory/runs/asf-1/brief.md and follow it.\n\n  ⎿  {error}\n\n\
         ╭────────────────────────────────╮\n│ > {input:<28} │\n╰────────────────────────────────╯\n  ? for shortcuts"
    )
}

/// The agent has ended its turn: Herdr calls it idle and its pane shows `screen`.
fn agent_idle_showing(f: &F, screen: &str) {
    fake(f)
        .script(serde_json::json!({ "info": [{"state": "idle"}], "screen": screen }))
        .unwrap();
}

fn api_events(f: &F) -> Vec<Event> {
    store(f)
        .events_since(0, 10_000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "run.api_error" || e.kind == "run.api_resend")
        .collect()
}

/// The prompts that reached the agent, oldest first.
fn prompts(f: &F) -> Vec<String> {
    fake(f)
        .log()
        .into_iter()
        .filter(|e| e.op == "prompt")
        .map(|e| e.args["text"].as_str().unwrap().to_string())
        .collect()
}

/// Seconds between an API event and the moment its `due_at` names.
fn wait_s(e: &Event) -> i64 {
    use time::format_description::well_known::Rfc3339;
    let at = |s: &str| time::OffsetDateTime::parse(s, &Rfc3339).unwrap();
    (at(e.payload["due_at"].as_str().unwrap()) - at(&e.ts)).whole_seconds()
}

/// Lets the wait before the next resend run out without sleeping: the newest event of the episode,
/// again, with a `due_at` long past.
fn wait_is_over(f: &F) {
    let run = active_run(f);
    let last = api_events(f).pop().expect("an API event to carry on from");
    store(f)
        .append_event(&NewEvent {
            kind: "run.api_error".into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some(LANE_ORCHESTRATOR.into()),
            payload: serde_json::json!({
                "error": last.payload["error"], "tool_calls": run.tool_calls,
                "resends": last.payload["resends"], "due_at": "2000-01-01T00:00:00Z", "gave_up": false,
            }),
        })
        .unwrap();
}

fn watch_once(f: &F) -> serde_json::Value {
    f.repo.ok(&["run", "watch", "--once"])
}

fn set_api_retries(f: &F, n: u32) {
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    assert!(s.contains("api_retries = 5"), "the template carries the default");
    std::fs::write(&cfg, s.replace("api_retries = 5", &format!("api_retries = {n}"))).unwrap();
}

#[test]
fn a_kickoff_that_died_on_an_api_error_is_sent_again_once_the_wait_is_over() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let kickoff = prompts(&f).remove(0);
    agent_idle_showing(&f, &pane_after(API_ERROR_LINE, ""));

    // the first sight only starts the wait of a minute
    let res = watch_once(&f);
    assert!(res["transitions"].as_array().unwrap().is_empty(), "{res}");
    let events = api_events(&f);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "run.api_error");
    assert!(events[0].payload["error"].as_str().unwrap().contains("ENOTFOUND"));
    assert!((59..=61).contains(&wait_s(&events[0])), "{}", wait_s(&events[0]));
    watch_once(&f);
    assert_eq!(
        prompts(&f).len(),
        1,
        "back-off: nothing goes out before the wait is over"
    );

    wait_is_over(&f);
    let res = watch_once(&f);
    assert_eq!(res["transitions"][0]["to"], "working", "{res}");
    assert!(
        res["transitions"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("kickoff"),
        "{res}"
    );
    assert_eq!(
        prompts(&f),
        vec![kickoff.clone(), kickoff],
        "the kick-off line again"
    );
    let sent = api_events(&f).pop().unwrap();
    assert_eq!(
        (sent.kind.as_str(), sent.payload["resends"].as_u64()),
        ("run.api_resend", Some(1))
    );
    assert_eq!(sent.payload["what"], "kickoff");
    assert!(
        (119..=121).contains(&wait_s(&sent)),
        "the next wait is two minutes"
    );

    // a resend is no new attempt, no review round and no BLOCKER
    let run = active_run(&f);
    assert_eq!((run.state, run.attempt), (RunState::Working, 1));
    assert_eq!(blockers(&f), 0);
    assert!(store(&f)
        .events_since(0, 10_000)
        .unwrap()
        .iter()
        .all(|e| !e.kind.contains("sent_back")));
}

#[test]
fn a_run_that_failed_mid_turn_gets_a_short_continue_message() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    patch_run(
        &f,
        RunPatch {
            tool_calls: Some(7),
            ..RunPatch::default()
        },
    );
    agent_idle_showing(&f, &pane_after("API Error: 529 overloaded_error", ""));
    watch_once(&f);
    wait_is_over(&f);
    let res = watch_once(&f);
    assert!(
        res["transitions"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("continue"),
        "{res}"
    );
    let sent = prompts(&f).pop().unwrap();
    assert!(
        sent.starts_with(
            "Your last turn ended with an API error; continue where you left off. The error may"
        ),
        "{sent}"
    );
    assert_eq!(api_events(&f).pop().unwrap().payload["what"], "continue");
}

#[test]
fn the_wait_doubles_with_every_resend_and_the_run_stalls_after_api_retries() {
    let f = setup();
    set_api_retries(&f, 2);
    f.repo.ok(&["run", "start", &f.issue]);
    patch_run(
        &f,
        RunPatch {
            tool_calls: Some(3),
            ..RunPatch::default()
        },
    );
    agent_idle_showing(&f, &pane_after(API_ERROR_LINE, ""));
    watch_once(&f);
    assert!((59..=61).contains(&wait_s(&api_events(&f)[0])));
    for expected in [120, 240] {
        wait_is_over(&f);
        agent_idle_showing(&f, &pane_after(API_ERROR_LINE, ""));
        let res = watch_once(&f);
        assert_eq!(res["transitions"][0]["to"], "working", "{res}");
        let wait = wait_s(&api_events(&f).pop().unwrap());
        assert!(
            (expected - 1..=expected + 1).contains(&wait),
            "{wait} vs {expected}"
        );
    }
    assert_eq!(prompts(&f).len(), 3, "the kick-off and two resends");
    assert_eq!(active_run(&f).state, RunState::Working);

    // the error again after the last allowed resend: the run gives up
    agent_idle_showing(&f, &pane_after(API_ERROR_LINE, ""));
    let res = watch_once(&f);
    assert_eq!(res["transitions"][0]["to"], "stalled", "{res}");
    let run = active_run(&f);
    assert_eq!((run.state, run.attempt), (RunState::Stalled, 1));
    assert!(run.exit_reason.unwrap().contains("ENOTFOUND"));
    let comments = store(&f).comments(&f.issue.parse().unwrap()).unwrap();
    let blocker = comments
        .iter()
        .find(|c| c.kind == CommentType::Blocker)
        .expect("a BLOCKER");
    assert!(
        blocker.body.contains("ENOTFOUND") && blocker.body.contains("api_retries"),
        "{}",
        blocker.body
    );
    assert_eq!(blockers(&f), 1);
    assert_eq!(prompts(&f).len(), 3, "nothing is sent after the run gave up");
    // a stalled run is left alone by the next passes
    agent_idle_showing(&f, &pane_after(API_ERROR_LINE, ""));
    watch_once(&f);
    assert_eq!((prompts(&f).len(), blockers(&f)), (3, 1));
}

#[test]
fn an_error_the_resend_cannot_cure_or_text_in_the_input_box_is_left_alone() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    // a rejected key: no event at all
    agent_idle_showing(&f, &pane_after("API Error: 401 Invalid API key", ""));
    watch_once(&f);
    assert!(api_events(&f).is_empty());
    // the human is typing something else into the box
    agent_idle_showing(&f, &pane_after(API_ERROR_LINE, "wait, one more thing"));
    watch_once(&f);
    wait_is_over(&f);
    watch_once(&f);
    assert_eq!(prompts(&f).len(), 1, "text in the input box is not typed over");
    // a working agent is not looked at
    fake(&f)
        .script(
            serde_json::json!({ "info": [{"state": "working"}], "screen": pane_after(API_ERROR_LINE, "") }),
        )
        .unwrap();
    let before = api_events(&f).len();
    watch_once(&f);
    assert_eq!(api_events(&f).len(), before);
}

#[test]
fn a_kickoff_line_that_claude_put_back_in_the_input_box_only_gets_its_enter() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let kickoff = prompts(&f).remove(0);
    agent_idle_showing(&f, &pane_after(API_ERROR_LINE, &kickoff));
    watch_once(&f);
    wait_is_over(&f);
    watch_once(&f);
    assert_eq!(prompts(&f).len(), 1, "the line is not typed a second time");
    let keys: Vec<_> = fake(&f)
        .log()
        .into_iter()
        .filter(|e| e.op == "send_keys")
        .map(|e| e.args["keys"].clone())
        .collect();
    assert_eq!(keys, vec![serde_json::json!(["enter"])]);
    assert_eq!(api_events(&f).pop().unwrap().kind, "run.api_resend");
}

#[test]
fn an_outage_the_agent_got_over_starts_the_count_again() {
    let f = setup();
    set_api_retries(&f, 1);
    f.repo.ok(&["run", "start", &f.issue]);
    agent_idle_showing(&f, &pane_after(API_ERROR_LINE, ""));
    watch_once(&f);
    wait_is_over(&f);
    watch_once(&f);
    assert_eq!(prompts(&f).len(), 2);
    // the agent worked (its hooks counted a tool call) and then met the next outage: a new episode
    patch_run(
        &f,
        RunPatch {
            tool_calls: Some(4),
            ..RunPatch::default()
        },
    );
    agent_idle_showing(&f, &pane_after(API_ERROR_LINE, ""));
    let res = watch_once(&f);
    assert!(
        res["transitions"].as_array().unwrap().is_empty(),
        "first sight again: {res}"
    );
    assert_eq!(active_run(&f).state, RunState::Working);
    assert_eq!(api_events(&f).pop().unwrap().payload["resends"], 0);
}

// ---- a gate stopped by the infrastructure is not a code failure (asf-158) ----

/// A gate that is stopped by its timeout for as many runs as the log has lines below `stops`, then
/// passes. A run that has to pass needs a `timeout_s` with room to start Python on a loaded machine.
fn stopped_gate(f: &F, stops: usize, timeout_s: u64) -> PathBuf {
    let dir = f.repo.path().join(".factory");
    let script = dir.join("stopped_gate.py");
    std::fs::write(
        &script,
        format!(
            "import sys, time\nlog = sys.argv[1]\ntry:\n    n = len(open(log).read().splitlines())\nexcept OSError:\n    n = 0\n\
             open(log, 'a').write('run\\n')\nif n < {stops}:\n    time.sleep(60)\n"
        ),
    )
    .unwrap();
    let log = dir.join("stopped_gate.log");
    let fwd = |p: &Path| p.to_str().unwrap().replace('\\', "/");
    let cfg = f.repo.path().join(".factory/config.toml");
    let mut s = std::fs::read_to_string(&cfg).unwrap();
    s.push_str(&format!(
        "\n[[gate]]\nname = \"flaky\"\ncmd = ['python', '{}', '{}']\ntimeout_s = {timeout_s}\n",
        fwd(&script),
        fwd(&log)
    ));
    std::fs::write(&cfg, s).unwrap();
    log
}

fn gate_runs(log: &Path) -> usize {
    std::fs::read_to_string(log).unwrap_or_default().lines().count()
}

fn rerun_events(f: &F) -> usize {
    store(f)
        .events_since(0, 10_000)
        .unwrap()
        .iter()
        .filter(|e| e.kind == "run.verify_rerun")
        .count()
}

#[test]
fn a_gate_stopped_by_the_infrastructure_is_run_again_once_and_a_pass_succeeds() {
    let f = setup();
    let log = stopped_gate(&f, 1, 10);
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let res = watch_once(&f);
    assert_eq!(res["transitions"][0]["to"], "succeeded", "{res}");
    assert_eq!(gate_runs(&log), 2, "stopped once, then passed");
    assert_eq!(rerun_events(&f), 1);
    assert_eq!(active_run(&f).state, RunState::Succeeded);
    assert_eq!(store(&f).merge_queue().unwrap().len(), 1);
    assert_eq!(blockers(&f), 0);
}

#[test]
fn a_second_infrastructure_stop_blocks_the_issue_and_says_so() {
    let f = setup();
    let log = stopped_gate(&f, 99, 1);
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let res = watch_once(&f);
    assert_eq!(res["transitions"][0]["to"], "failed", "{res}");
    assert_eq!(gate_runs(&log), 2, "one automatic rerun, not more");
    assert_eq!(rerun_events(&f), 1);
    let run = active_run(&f);
    assert_eq!(run.state, RunState::Failed);
    assert!(
        run.exit_reason.as_deref().unwrap().contains("infrastructure"),
        "{run:?}"
    );
    let comments = store(&f).comments(&f.issue.parse().unwrap()).unwrap();
    let blocker = comments
        .iter()
        .find(|c| c.kind == CommentType::Blocker)
        .expect("a BLOCKER");
    assert!(
        blocker.body.contains("infrastructure") && blocker.body.contains("flaky"),
        "{}",
        blocker.body
    );
    assert_eq!(issue_status(&f), "blocked");
    // an operator-triggered verification of the same commit does not rerun by itself again
    f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(gate_runs(&log), 3);
    assert_eq!(rerun_events(&f), 1);
}

/// The payloads of the `run.verify_rerun` events.
fn rerun_payloads(f: &F) -> Vec<serde_json::Value> {
    store(f)
        .events_since(0, 10_000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "run.verify_rerun")
        .map(|e| e.payload)
        .collect()
}

/// A gate named `odd` that runs `cmd`, added to the config.
fn add_gate(f: &F, cmd: &str) {
    let cfg = f.repo.path().join(".factory/config.toml");
    let mut s = std::fs::read_to_string(&cfg).unwrap();
    s.push_str(&format!(
        "\n[[gate]]\nname = \"odd\"\ncmd = {cmd}\ntimeout_s = 10\n"
    ));
    std::fs::write(&cfg, s).unwrap();
}

#[test]
fn the_rerun_event_says_why_and_keeps_the_redacted_end_of_the_output() {
    let f = setup();
    let script = f.repo.path().join(".factory/loud_gate.py");
    std::fs::write(
        &script,
        "import time\nprint('reading /home/anna/app/data.txt', flush=True)\ntime.sleep(60)\n",
    )
    .unwrap();
    let cfg = f.repo.path().join(".factory/config.toml");
    let mut s = std::fs::read_to_string(&cfg).unwrap();
    s.push_str(&format!(
        "\n[[gate]]\nname = \"odd\"\ncmd = ['python', '{}']\ntimeout_s = 10\n",
        script.to_str().unwrap().replace('\\', "/")
    ));
    std::fs::write(&cfg, s).unwrap();
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    watch_once(&f);
    let payload = rerun_payloads(&f).pop().expect("a rerun event");
    assert_eq!(payload["gate"], "odd", "{payload}");
    assert_eq!(payload["reason"], "timeout", "{payload}");
    assert_eq!(payload["limit_s"], 10, "{payload}");
    assert_eq!(payload["why"], "it ran past its timeout of 10 s", "{payload}");
    let tail = payload["tail"].as_str().unwrap();
    assert!(tail.contains("reading ~/app/data.txt"), "{tail}");
    assert!(!tail.contains("anna"), "{tail}");
    let run = active_run(&f);
    assert!(
        run.exit_reason
            .as_deref()
            .unwrap()
            .contains("Reason: it ran past its timeout of 10 s."),
        "{run:?}"
    );
}

#[test]
fn a_gate_without_an_exit_code_that_klobuk_did_not_stop_says_so_with_its_last_line() {
    let f = setup();
    add_gate(&f, "['no-such-gate-program']");
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    watch_once(&f);
    let payload = rerun_payloads(&f).pop().expect("a rerun event");
    assert_eq!(payload["reason"], "no_exit_code", "{payload}");
    let why = payload["why"].as_str().unwrap();
    assert!(
        why.starts_with(
            "it ended without an exit code and klobuk did not stop it; its last output line: cannot start `no-such-gate-program`"
        ),
        "{why}"
    );
}

#[test]
fn a_failing_test_that_quotes_a_linker_lock_goes_back_to_the_worker() {
    let f = setup();
    add_gate(
        &f,
        r#"['python', '-c', "import sys; print('---- a::b stdout ----'); print('LINK : fatal error LNK1104: cannot open file a.exe'); sys.exit(101)"]"#,
    );
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let res = watch_once(&f);
    assert_eq!(res["transitions"][0]["to"], "working", "{res}");
    assert!(rerun_payloads(&f).is_empty());
}

// ---- a turn that ends because the account's usage limit was reached (asf-253) ----

/// The screen text klobuk matches, as https://code.claude.com/docs/en/errors words it.
const SESSION_LIMIT_LINE: &str = "You've hit your session limit · resets 3:45pm";
/// How the message after a reset starts; the whole text is pinned next to it in `worker.rs`.
const LIMIT_CONTINUE: &str = "The usage limit has reset; continue where you left off. Hours may have passed";

fn limit_events(f: &F) -> Vec<Event> {
    store(f)
        .events_since(0, 10_000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "run.limit_paused" || e.kind == "run.limit_continued")
        .collect()
}

/// The reset has passed: the newest pause again, with a `resume_at` long ago.
fn limit_has_reset(f: &F) {
    let run = active_run(f);
    let mut payload = limit_events(f).pop().expect("a pause to carry on from").payload;
    payload["resume_at"] = "2000-01-01T00:00:00Z".into();
    store(f)
        .append_event(&NewEvent {
            kind: "run.limit_paused".into(),
            issue_id: Some(run.issue_id.clone()),
            run_id: Some(run.id.clone()),
            actor: Some(LANE_ORCHESTRATOR.into()),
            payload,
        })
        .unwrap();
}

#[test]
fn a_session_stopped_by_the_usage_limit_waits_for_the_reset_and_gets_one_continue_message() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    patch_run(
        &f,
        RunPatch {
            tool_calls: Some(4),
            ..RunPatch::default()
        },
    );
    agent_idle_showing(&f, &pane_after(SESSION_LIMIT_LINE, ""));

    let res = watch_once(&f);
    let detail = res["transitions"][0]["detail"].as_str().unwrap();
    assert!(detail.contains("usage limit"), "{res}");
    assert_eq!(
        res["transitions"][0]["to"], "working",
        "paused, not failed: {res}"
    );
    let events = limit_events(&f);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload["window"], "five_hour");
    assert_eq!(events[0].payload["message"], SESSION_LIMIT_LINE);

    // until the reset nothing goes out, however often it looks; no BLOCKER, no stall
    for _ in 0..3 {
        let res = watch_once(&f);
        assert!(res["transitions"].as_array().unwrap().is_empty(), "{res}");
    }
    assert_eq!(prompts(&f).len(), 1, "only the kick-off");
    assert_eq!(active_run(&f).state, RunState::Working);
    assert_eq!(blockers(&f), 0);
    assert!(api_events(&f).is_empty(), "not an API error");

    limit_has_reset(&f);
    watch_once(&f);
    let sent = prompts(&f).pop().unwrap();
    assert!(sent.starts_with(LIMIT_CONTINUE), "{sent}");
    assert_eq!(limit_events(&f).pop().unwrap().kind, "run.limit_continued");
    // the old message may still be on the screen: no second send
    watch_once(&f);
    watch_once(&f);
    assert_eq!(prompts(&f).len(), 2);
    assert_eq!(active_run(&f).state, RunState::Working);
}

#[test]
fn the_continue_message_is_not_typed_over_what_stands_in_the_input_box() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    agent_idle_showing(&f, &pane_after(SESSION_LIMIT_LINE, "let me think"));
    watch_once(&f);
    limit_has_reset(&f);
    watch_once(&f);
    assert_eq!(prompts(&f).len(), 1);
}

// ---- `watch` leaves an over_budget run alone (asf-287) ----

fn agent_reports(f: &F, state: &str) {
    fake(f)
        .script(serde_json::json!({ "info": [{ "state": state }] }))
        .unwrap();
}

#[test]
fn watch_leaves_an_over_budget_run_alone_until_the_budget_is_raised() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    status_line(&f, 6.0);
    let reason = active_run(&f).exit_reason;
    for state in ["working", "blocked", "working"] {
        agent_reports(&f, state);
        let res = watch_once(&f);
        assert!(
            res["transitions"].as_array().unwrap().is_empty(),
            "{state}: {res}"
        );
        let run = active_run(&f);
        assert_eq!(
            (run.state, run.exit_reason),
            (RunState::OverBudget, reason.clone()),
            "{state}"
        );
    }

    // once raised, the run is watched like any other: a dialog that is still open is noticed
    f.repo.ok(&["run", "budget", &f.issue, "14"]);
    agent_reports(&f, "blocked");
    let res = watch_once(&f);
    assert_eq!(res["transitions"][0]["to"], "blocked", "{res}");
}

#[test]
fn a_run_stopped_by_the_tool_call_cap_stays_stopped_while_its_agent_keeps_working() {
    let f = setup();
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    assert!(
        s.contains("max_tool_calls = 1000"),
        "config template lacks the cap"
    );
    std::fs::write(&cfg, s.replace("max_tool_calls = 1000", "max_tool_calls = 2")).unwrap();
    f.repo.ok(&["run", "start", &f.issue]);
    let post_tool = serde_json::json!({
        "session_id": "s", "transcript_path": "C:/x.jsonl", "hook_event_name": "PostToolUse",
        "tool_name": "Bash", "tool_input": {"command": "ls"}, "tool_response": {"stdout": ""},
        "tool_use_id": "t", "duration_ms": 1
    });
    for _ in 0..3 {
        hook_call(&f, "post-tool", &post_tool);
    }
    assert_eq!(active_run(&f).state, RunState::OverBudget);

    agent_reports(&f, "working");
    for _ in 0..3 {
        watch_once(&f);
        // right after the pass, before any hook could put the state back
        assert_eq!(active_run(&f).state, RunState::OverBudget);
        assert!(!edit_allowed(&f));
        hook_call(&f, "post-tool", &post_tool);
    }
}

#[test]
fn a_start_that_was_refused_stays_blocked_on_the_next_watch() {
    let f = setup();
    start_window(&f, 1_200);
    fake(&f)
        .script(serde_json::json!({ "start_agent": vec![serde_json::json!({"error": "pane_busy"}); 60] }))
        .unwrap();
    f.repo.err(&["run", "start", &f.issue]);
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"].as_array().unwrap().len(), 0, "{res}");
    assert_eq!(
        active_run(&f).state,
        RunState::Blocked,
        "kept for inspection, not lost"
    );
    assert_eq!(count_op(&f, "close_workspace"), 0, "the workspace is kept");
    // the claim is kept: the issue is not offered for a new start
    let shown = f.repo.ok(&["issue", "show", &f.issue]);
    assert_eq!(shown["issue"]["status"], "in-progress", "{shown}");
}

#[test]
fn a_run_waiting_for_the_gate_slot_is_no_session_to_read_limits_from() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let finishing = RunPatch {
        state: Some(RunState::Finishing),
        ..RunPatch::default()
    };
    store(&f).update_run(&active_run(&f).id, &finishing).unwrap();
    // a reading six minutes old, older than `max_reading_age_minutes`
    let private = f.repo.path().join("limits-home/private.toml");
    std::fs::create_dir_all(private.parent().unwrap()).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let reading = serde_json::json!({
        "five_hour": {
            "used_percentage": 33.0, "resets_at": now + 3_600, "observed_at": now - 360, "source": "session"
        },
        "seven_day": null
    });
    std::fs::write(private.with_file_name("limits.json"), reading.to_string()).unwrap();
    let out = f
        .repo
        .klobuk_private(&private)
        .args(["tui", "--once", "--view", "board"])
        .env("KLOBUK_USAGE_PROBE", "off")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(text.contains("limits: not measured"), "{text}");
    assert!(!text.contains("limits: unknown"), "{text}");
}

// ---- the dialog signals of the worker's hooks (asf-314) --------------------------------------------

/// Sends the hook input of one AskUserQuestion dialog event.
fn dialog_hook(f: &F, command: &str, event: &str) -> String {
    common::set_questions(f.repo.path(), "dialog");
    let input = serde_json::json!({ "questions": [{
        "question": "Which colour?", "header": "Colour",
        "options": [{ "label": "Blue", "description": "a" }, { "label": "Green", "description": "b" }]
    }] });
    let mut payload = serde_json::json!({
        "session_id": "s", "transcript_path": "C:/x.jsonl", "hook_event_name": event,
        "tool_name": "AskUserQuestion", "tool_use_id": "t1", "tool_input": input
    });
    if event == "PostToolUse" {
        payload["tool_response"] = serde_json::json!({ "answers": { "Which colour?": "Blue" } });
    }
    if event == "Interrupt" {
        payload = serde_json::json!({
            "session_id": "s", "transcript_path": "C:/x.jsonl", "hook_event_name": event,
            "source": "user", "reason": "permission_denied", "via": "terminal"
        });
    }
    hook_call(f, command, &payload)
}

fn event_kinds(f: &F) -> Vec<String> {
    let events = store(f).events_since(0, 500).unwrap();
    events
        .into_iter()
        .map(|e| e.kind)
        .filter(|k| k.starts_with("dialog."))
        .collect()
}

#[test]
fn an_interrupt_closes_the_open_dialog_and_blocks_nothing() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    // an Esc without a dialog leaves no record
    assert_eq!(dialog_hook(&f, "stop", "Interrupt"), "");
    assert!(event_kinds(&f).is_empty(), "{:?}", event_kinds(&f));
    dialog_hook(&f, "pre-tool", "PreToolUse");
    assert_eq!(dialog_hook(&f, "stop", "Interrupt"), "");
    assert_eq!(event_kinds(&f), ["dialog.asked", "dialog.closed"]);
    agent_reports(&f, "idle");
    let res = watch_once(&f);
    let detail = res["transitions"][0]["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("dialog closed without a choice"), "{res}");
}

#[test]
fn a_returned_dialog_is_recorded_as_returned() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    dialog_hook(&f, "pre-tool", "PreToolUse");
    dialog_hook(&f, "post-tool", "PostToolUse");
    assert_eq!(event_kinds(&f), ["dialog.asked", "dialog.returned"]);
}

// ---- questions klobuk holds itself (asf-319) --------------------------------------------------------

fn colour_question() -> serde_json::Value {
    serde_json::json!({
        "session_id": "s", "transcript_path": "C:/x.jsonl", "hook_event_name": "PreToolUse",
        "tool_name": "AskUserQuestion", "tool_use_id": "t1", "tool_input": { "questions": [{
            "question": "Which colour?", "header": "Colour", "multiSelect": false,
            "options": [{ "label": "Blue", "description": "a" }, { "label": "Green", "description": "b" }]
        }] }
    })
}

/// Starts the waiting hook of the worker; a minute of its wait lasts `minute_ms`.
fn spawn_ask(f: &F, minute_ms: &str) -> std::process::Child {
    spawn_hook_ask(f, minute_ms, &colour_question())
}

fn spawn_hook_ask(f: &F, minute_ms: &str, call: &serde_json::Value) -> std::process::Child {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new(env!("CARGO_BIN_EXE_klobuk"))
        .args(["hook", "pre-tool"])
        .current_dir(wt(f))
        .env_remove("KLOBUK_ISSUE")
        .env("KLOBUK_RUN", active_run(f).id)
        .env("KLOBUK_TEST_MINUTE_MS", minute_ms)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let input = call.to_string();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    child
}

/// The decision of the hook, once it has ended.
fn hook_decision(mut child: std::process::Child) -> serde_json::Value {
    let started = std::time::Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(started.elapsed().as_secs() < 120, "the hook did not end");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    serde_json::from_slice(&out.stdout).expect("a JSON decision")
}

fn answer_colour(f: &F) {
    let q = store(f)
        .comments(&f.issue.parse().unwrap())
        .unwrap()
        .into_iter()
        .find(|c| c.kind == CommentType::Question)
        .expect("the recorded question");
    let id = q.id.to_string();
    f.repo.ok(&[
        "--lane",
        "human",
        "issue",
        "comment",
        &f.issue,
        "--type",
        "ANSWER",
        "--reply-to",
        &id,
        "--body",
        "Blue",
    ]);
}

/// How often the runtime was asked about the pane or the agent, or typed into.
fn pane_ops(f: &F) -> usize {
    ["info", "read", "read_visible", "send_keys", "prompt"]
        .iter()
        .map(|op| count_op(f, op))
        .sum()
}

#[test]
fn a_held_question_goes_to_its_answer_without_the_pane_or_the_agent_state() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    fake(&f)
        .script(serde_json::json!({ "info": [{ "state": "idle" }], "screen": "" }))
        .unwrap();
    let before = pane_ops(&f);
    let child = spawn_ask(&f, "60000");
    let started = std::time::Instant::now();
    while active_run(&f).state != RunState::Blocked {
        assert!(started.elapsed().as_secs() < 120, "the run never waited");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    for _ in 0..3 {
        watch_once(&f);
    }
    assert_eq!(active_run(&f).state, RunState::Blocked);
    let (code, _, message) = f.repo.err(&["run", "keys", &f.issue, "y"]);
    assert_eq!(code, 3, "{message}");
    assert!(message.contains("--type ANSWER"), "{message}");
    answer_colour(&f);
    let v = hook_decision(child);
    assert_eq!(
        v["hookSpecificOutput"]["updatedInput"]["answers"]["Which colour?"],
        "Blue"
    );
    assert_eq!(pane_ops(&f), before);
    assert_eq!(active_run(&f).state, RunState::Working);
}

#[test]
fn an_answer_after_the_wait_is_typed_once_the_turn_has_ended() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let v = hook_decision(spawn_ask(&f, "10"));
    assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
    let sent = prompts(&f).len();
    // the worker still commits: the run goes on waiting
    agent_reports(&f, "working");
    watch_once(&f);
    assert_eq!(active_run(&f).state, RunState::Blocked);
    answer_colour(&f);
    watch_once(&f);
    assert_eq!(prompts(&f).len(), sent, "nothing is typed while the worker works");
    agent_reports(&f, "idle");
    watch_once(&f);
    let now = prompts(&f);
    assert_eq!(now.len(), sent + 1);
    let text = now.last().unwrap();
    assert!(
        text.contains("The owner answered on") && text.contains("`Which colour?` -> Blue"),
        "{text}"
    );
    assert_eq!(active_run(&f).state, RunState::Working);
    watch_once(&f);
    assert_eq!(prompts(&f).len(), sent + 1, "typed once");
}

fn until_true(what: &str, mut ready: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !ready() {
        assert!(started.elapsed().as_secs() < 120, "timed out waiting for {what}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

fn events_named(f: &F, kind: &str) -> Vec<Event> {
    let all = store(f).events_since(0, 10_000).unwrap();
    all.into_iter().filter(|e| e.kind == kind).collect()
}

fn comments_of(f: &F, kind: CommentType) -> Vec<Comment> {
    let all = store(f).comments(&f.issue.parse().unwrap()).unwrap();
    all.into_iter().filter(|c| c.kind == kind).collect()
}

fn interrupt(f: &F) {
    let stdin = serde_json::json!({ "hook_event_name": "Interrupt", "source": "user" });
    hook_call(f, "stop", &stdin);
}

#[test]
fn a_question_asked_again_after_esc_is_held_again() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    agent_reports(&f, "working");
    let mut first = spawn_ask(&f, "2000");
    until_true("the run to wait", || active_run(&f).state == RunState::Blocked);
    interrupt(&f);
    first.kill().unwrap();
    first.wait().unwrap();
    let again = spawn_ask(&f, "2000");
    until_true("the second call", || events_named(&f, "dialog.asked").len() == 2);
    until_true("the run to wait again", || {
        active_run(&f).state == RunState::Blocked
    });
    watch_once(&f);
    assert_eq!(active_run(&f).state, RunState::Blocked);
    let (code, _, message) = f.repo.err(&["run", "keys", &f.issue, "y"]);
    assert_eq!(code, 3, "{message}");
    // a second Esc counts too
    interrupt(&f);
    let closed = events_named(&f, "dialog.closed");
    assert_eq!(closed.len(), 2);
    assert_eq!(closed[1].payload["ids"], closed[0].payload["ids"]);
    let mut again = again;
    again.kill().unwrap();
    again.wait().unwrap();
}

#[test]
fn a_permission_prompt_after_the_wait_reaches_the_owner() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    hook_decision(spawn_ask(&f, "10"));
    let sent = prompts(&f).len();
    let prompts_reported = |f: &F| {
        comments_of(f, CommentType::Blocker)
            .iter()
            .filter(|c| c.body.contains("waiting for input"))
            .count()
    };
    let screen = "Bash command: git commit\nDo you want to proceed?";
    let shows = |f: &F, state: &str| {
        fake(f)
            .script(serde_json::json!({ "info": [{ "state": state }], "screen": screen }))
            .unwrap();
        watch_once(f);
    };
    // a key for a prompt the loop has not seen yet is no answer either
    shows(&f, "working");
    fake(&f)
        .script(serde_json::json!({ "info": [{ "state": "blocked" }], "screen": screen }))
        .unwrap();
    f.repo.ok(&["run", "keys", &f.issue, "y"]);
    assert!(comments_of(&f, CommentType::Answer).is_empty());
    // before the answer
    shows(&f, "blocked");
    shows(&f, "blocked");
    assert_eq!(prompts_reported(&f), 1, "reported, and once");
    // a key for the prompt is no answer to the question
    f.repo.ok(&["run", "keys", &f.issue, "y"]);
    assert!(comments_of(&f, CommentType::Answer).is_empty());
    shows(&f, "working");
    assert_eq!(
        active_run(&f).state,
        RunState::Blocked,
        "the question is still open"
    );
    // after the answer
    answer_colour(&f);
    shows(&f, "blocked");
    assert_eq!(prompts_reported(&f), 2);
    assert_eq!(prompts(&f).len(), sent);
    shows(&f, "working");
    assert_eq!(
        active_run(&f).state,
        RunState::Working,
        "nothing left to wait for"
    );
    agent_reports(&f, "idle");
    watch_once(&f);
    assert_eq!(prompts(&f).len(), sent + 1);
}

#[test]
fn run_reply_does_not_swallow_an_answer_that_was_not_typed() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let scope = "SCOPE: docs/a.md because the page is there";
    let mut call = colour_question();
    let colour = call["tool_input"]["questions"][0].clone();
    call["tool_input"]["questions"] = serde_json::json!([
        { "question": scope, "header": "Scope", "multiSelect": false, "options": [
            { "label": "Grant docs/a.md", "description": "a" }, { "label": "Refuse", "description": "b" }] },
        colour,
    ]);
    hook_decision(spawn_hook_ask(&f, "10", &call));
    agent_reports(&f, "idle");
    watch_once(&f);
    let asked = comments_of(&f, CommentType::Question);
    let id = asked[0].id.to_string();
    f.repo.ok(&[
        "--lane",
        "human",
        "issue",
        "comment",
        &f.issue,
        "--type",
        "ANSWER",
        "--reply-to",
        &id,
        "--body",
        "Grant docs/a.md",
    ]);
    f.repo.ok(&["run", "reply", &f.issue, "Blue"]);
    // the turn the reply started has ended
    agent_reports(&f, "idle");
    watch_once(&f);
    let typed = prompts(&f).join("\n");
    assert!(typed.contains("Grant docs/a.md"), "{typed}");
    let shown = f.repo.ok(&["issue", "show", &f.issue]);
    assert!(shown.to_string().contains("docs/a.md\""), "{shown}");
}

/// What `run list` advises for a held run has to work: the text is the answer, through the store.
#[test]
fn the_advised_run_reply_answers_every_held_question_and_types_nothing() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    agent_reports(&f, "working");
    let before = pane_ops(&f);
    let mut call = colour_question();
    let mut second = call["tool_input"]["questions"][0].clone();
    second["question"] = "Which size?".into();
    call["tool_input"]["questions"]
        .as_array_mut()
        .unwrap()
        .push(second);
    let child = spawn_hook_ask(&f, "2000", &call);
    until_true("the run to wait", || active_run(&f).state == RunState::Blocked);
    let out = f.repo.klobuk().args(["run", "list"]).output().unwrap();
    let listed = String::from_utf8_lossy(&out.stdout);
    let advice = format!("klobuk run reply {} ", f.issue);
    assert!(listed.contains(&advice), "{listed}");
    f.repo.ok(&["run", "reply", &f.issue, "the usual one"]);
    let v = hook_decision(child);
    let answers = &v["hookSpecificOutput"]["updatedInput"]["answers"];
    assert_eq!(answers["Which colour?"], "the usual one");
    assert_eq!(answers["Which size?"], "the usual one");
    assert_eq!(pane_ops(&f), before);
}

#[test]
fn a_prompt_that_is_a_pending_permission_request_gets_no_generic_blocker() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let run = active_run(&f);
    let asked = store(&f)
        .request_permission(&run.id, "Bash", r#"{"command":"make orchard"}"#)
        .unwrap();
    fake(&f)
        .script(serde_json::json!({ "info": [{"state": "blocked"}], "screen": "Allow Bash(make)? (y/n)" }))
        .unwrap();
    let res = f.repo.ok(&["run", "watch"]);
    assert_eq!(res["transitions"], serde_json::json!([]), "{res}");
    assert_eq!(active_run(&f).state, RunState::Working);
    assert_eq!(blockers(&f), 0);

    // neither is a session that looks idle while its hook waits taken for one that stopped on an error
    agent_idle_showing(&f, &pane_after(API_ERROR_LINE, ""));
    let res = watch_once(&f);
    assert_eq!(res["transitions"], serde_json::json!([]), "{res}");
    assert!(api_events(&f).is_empty());
    fake(&f)
        .script(serde_json::json!({ "info": [{"state": "blocked"}], "screen": "Allow Bash(make)? (y/n)" }))
        .unwrap();

    // the hook gave up: the screen, the blocker and the keys are today's path again
    store(&f).close_permission(asked.id).unwrap();
    let res = f.repo.ok(&["run", "watch"]);
    assert_eq!(res["transitions"][0]["to"], "blocked", "{res}");
    assert_eq!(blockers(&f), 1);
}

// ---- [commits] ----------------------------------------------------------------------------------

/// The worker's `add src/greet.rs` commit breaks all three rules once these are on.
fn turn_commit_rules_on(f: &F) {
    for (key, value) in [
        ("commits.max_subject_chars", "14"),
        ("commits.conventional_subject", "true"),
        ("commits.forbidden_trailers", "[\"Made-with:*\"]"),
    ] {
        f.repo.set_config(key, value);
    }
}

fn reword_head(f: &F, message: &str) {
    git(
        &wt(f),
        &[
            "-c",
            "user.name=w",
            "-c",
            "user.email=w@x",
            "commit",
            "--amend",
            "-q",
            "-m",
            message,
        ],
    );
}

#[test]
fn verification_and_run_verify_fail_a_branch_whose_commit_breaks_a_rule() {
    let f = setup();
    no_send_back(&f);
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    // on only now, or `issue finish` itself would refuse
    turn_commit_rules_on(&f);
    reword_head(&f, "add src/greet.rs\n\nMade-with: some tool");
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "failed", "{res}");
    let reason = active_run(&f).exit_reason.unwrap();
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(wt(&f))
        .output()
        .unwrap();
    let hash = String::from_utf8(out.stdout).unwrap();
    for part in [
        hash.trim(),
        "\"add src/greet.rs\"",
        "16 characters, [commits] max_subject_chars allows 14",
        "conventional_subject",
        "`Made-with` trailer matches `Made-with:*`",
    ] {
        assert!(reason.contains(part), "{part}: {reason}");
    }
    assert_eq!(blockers(&f), 1);
    assert!(store(&f).merge_queue().unwrap().is_empty());

    let res = f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(res["to"], "failed", "{res}");

    reword_head(&f, "feat: greet");
    let res = f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(res["to"], "succeeded", "{res}");
    assert_eq!(store(&f).merge_queue().unwrap().len(), 1);
}

#[test]
fn a_broken_commit_rule_goes_back_to_the_worker_like_a_failed_gate() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    // on only now, or `issue finish` itself would refuse
    turn_commit_rules_on(&f);
    fake(&f)
        .script(serde_json::json!({ "info": [{"state": "idle"}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "working", "{res}");
    assert_eq!(blockers(&f), 0);
    let file =
        std::fs::read_to_string(wt(&f).join(".factory/runs").join(&f.issue).join("gate-1.md")).unwrap();
    for part in [
        "# Commit rule failure 1",
        "max_subject_chars allows 14",
        "amend! <hash>",
        "rebase -i --autosquash --rebase-merges <oldest hash>~1",
    ] {
        assert!(file.contains(part), "{part}: {file}");
    }
    assert!(!file.contains("a gate failed"), "{file}");
}

#[test]
fn a_failed_gate_and_a_broken_commit_rule_go_back_together() {
    let f = setup();
    add_fixed_file_gate(&f);
    f.repo.set_config("gate.max_rounds", "2");
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    // on only now, or `issue finish` itself would refuse
    turn_commit_rules_on(&f);
    fake(&f)
        .script(serde_json::json!({ "info": [{"state": "idle"}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "working", "{res}");
    let file =
        std::fs::read_to_string(wt(&f).join(".factory/runs").join(&f.issue).join("gate-1.md")).unwrap();
    for part in ["max_subject_chars allows 14", "a gate failed", "fix missing"] {
        assert!(file.contains(part), "{part}: {file}");
    }
}

/// Follows the send-back file with several bad commits, the newest one included: the commands it gives
/// must leave a branch that passes the next verification.
#[test]
fn the_reword_advice_works_for_several_commits_in_one_go() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    commit_in(&wt(&f), "src/one.rs", "");
    commit_in(&wt(&f), "src/two.rs", "");
    worker_finishes(&f);
    // on only now, or `issue finish` itself would refuse
    turn_commit_rules_on(&f);
    fake(&f)
        .script(serde_json::json!({ "info": [{"state": "idle"}] }))
        .unwrap();
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "working", "{res}");
    let file =
        std::fs::read_to_string(wt(&f).join(".factory/runs").join(&f.issue).join("gate-1.md")).unwrap();
    for part in [
        "for every commit named above, the newest included",
        "`git commit --allow-empty --only -m \"amend! <hash>\" -m \"<the whole new message>\"`",
        "Only then, once",
        "`git -c sequence.editor=true rebase -i --autosquash --rebase-merges <oldest hash>~1`",
    ] {
        assert!(file.contains(part), "{part}: {file}");
    }

    // the hashes as the file lists them, oldest first, each commit once
    let mut hashes: Vec<&str> = Vec::new();
    for line in file.lines().filter_map(|l| l.strip_prefix("commit ")) {
        let hash = line.split(' ').next().unwrap();
        if !hashes.contains(&hash) {
            hashes.push(hash);
        }
    }
    assert_eq!(hashes.len(), 3, "{file}");
    let run = |args: &[&str]| {
        let mut full = vec!["-c", "user.name=w", "-c", "user.email=w@x"];
        full.extend_from_slice(args);
        git(&wt(&f), &full);
    };
    for (n, hash) in hashes.iter().enumerate() {
        let marker = format!("amend! {hash}");
        let message = format!("feat: step {n}");
        run(&[
            "commit",
            "-q",
            "--allow-empty",
            "--only",
            "-m",
            &marker,
            "-m",
            &message,
        ]);
    }
    let oldest = format!("{}~1", hashes[0]);
    run(&[
        "-c",
        "sequence.editor=true",
        "rebase",
        "-q",
        "-i",
        "--autosquash",
        "--rebase-merges",
        &oldest,
    ]);

    let report = wt(&f).join(".factory/runs").join(&f.issue).join("report.md");
    f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "finish",
        &f.issue,
        "--report",
        report.to_str().unwrap(),
    ]);
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "succeeded", "{res}");
}

/// `issue finish` as the worker runs it, with the report already written.
fn finish_args(f: &F) -> Vec<String> {
    let report = wt(f).join(".factory/runs").join(&f.issue).join("report.md");
    std::fs::write(&report, "# done\n").unwrap();
    [
        "--lane",
        &f.issue,
        "issue",
        "finish",
        &f.issue,
        "--report",
        report.to_str().unwrap(),
    ]
    .map(String::from)
    .to_vec()
}

fn short_head(dir: &Path) -> String {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn finish_refuses_a_broken_commit_rule_and_goes_through_after_the_reword() {
    let f = setup();
    turn_commit_rules_on(&f);
    f.repo.ok(&["run", "start", &f.issue]);
    commit_in(&wt(&f), "src/first.rs", "");
    let first = short_head(&wt(&f));
    commit_in(&wt(&f), "src/second.rs", "");
    let second = short_head(&wt(&f));
    let args = finish_args(&f);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let before = (
        issue_json(&f),
        active_run(&f).state,
        store(&f).comments(&f.issue.parse().unwrap()).unwrap().len(),
    );

    let (code, ecode, msg) = f.repo.err(&args);
    assert_eq!((code, ecode.as_str()), (3, "conflict"), "{msg}");
    for part in [
        format!("commit {first} \"add src/first.rs\""),
        format!("commit {second} \"add src/second.rs\""),
        "max_subject_chars allows 14".into(),
        "conventional_subject".into(),
        "for every commit named above, the newest included".into(),
        "`git -c sequence.editor=true rebase -i --autosquash --rebase-merges <oldest hash>~1`".into(),
    ] {
        assert!(msg.contains(&part), "{part}: {msg}");
    }
    let after = (
        issue_json(&f),
        active_run(&f).state,
        store(&f).comments(&f.issue.parse().unwrap()).unwrap().len(),
    );
    assert_eq!(after, before, "a refused finish changes nothing");

    // the advice, as the message gives it
    let run = |args: &[&str]| {
        let mut full = vec!["-c", "user.name=w", "-c", "user.email=w@x"];
        full.extend_from_slice(args);
        git(&wt(&f), &full);
    };
    for (hash, message) in [(&first, "feat: one"), (&second, "feat: two")] {
        let marker = format!("amend! {hash}");
        run(&[
            "commit",
            "-q",
            "--allow-empty",
            "--only",
            "-m",
            &marker,
            "-m",
            message,
        ]);
    }
    let oldest = format!("{first}~1");
    run(&[
        "-c",
        "sequence.editor=true",
        "rebase",
        "-q",
        "-i",
        "--autosquash",
        "--rebase-merges",
        &oldest,
    ]);

    let done = f.repo.ok(&args);
    assert_eq!(done["issue"]["status"], "in-review", "{done}");
    let sent_back = store(&f)
        .events_since(0, 10_000)
        .unwrap()
        .iter()
        .filter(|e| e.kind == "run.fix_sent_back")
        .count();
    assert_eq!(sent_back, 0, "a refused finish is not a send-back round");
}

#[test]
fn finish_after_a_failed_verification_still_refuses_a_broken_commit_rule() {
    let f = setup();
    add_fixed_file_gate(&f);
    f.repo.set_config("commits.max_subject_chars", "30");
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let res = f.repo.ok(&["run", "watch", "--once"]);
    assert_eq!(res["transitions"][0]["to"], "failed", "{res}");
    commit_in(&wt(&f), "src/fixed.rs", "");
    reword_head(&f, "feat: add the file the failed gate asks for");
    let args = finish_args(&f);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let state = || {
        (
            issue_json(&f),
            active_run(&f).state,
            store(&f).comments(&f.issue.parse().unwrap()).unwrap().len(),
        )
    };
    let before = state();
    assert_eq!(before.1, RunState::Failed);

    let (code, ecode, msg) = f.repo.err(&args);
    assert_eq!((code, ecode.as_str()), (3, "conflict"), "{msg}");
    assert!(msg.contains("max_subject_chars allows 30"), "{msg}");
    assert_eq!(state(), before, "a refused finish changes nothing");

    reword_head(&f, "feat: add the fix");
    let done = f.repo.ok(&args);
    assert_eq!(done["issue"]["status"], "in-review", "{done}");
    assert_eq!(active_run(&f).state, RunState::Failed);
}

#[test]
fn finish_with_commit_rules_on_goes_through_when_the_runs_worktree_is_gone() {
    let f = setup();
    turn_commit_rules_on(&f);
    f.repo.ok(&["run", "start", &f.issue]);
    commit_in(&wt(&f), "src/one.rs", "");
    std::fs::remove_dir_all(wt(&f)).unwrap();
    let report = f.repo.path().join("report.md");
    std::fs::write(&report, "# done\n").unwrap();
    let done = f
        .repo
        .ok(&["issue", "finish", &f.issue, "--report", report.to_str().unwrap()]);
    assert_eq!(done["issue"]["status"], "in-review", "{done}");
}

// ---- a run changed while its gates run (asf-354) ----

/// A gate that logs its run and then waits for the returned release file before it exits with `code`.
/// Without a release it lasts until its `timeout_s`.
fn held_gate(f: &F, code: i32, timeout_s: u64) -> (PathBuf, PathBuf) {
    let dir = f.repo.path().join(".factory");
    let script = dir.join("held_gate.py");
    std::fs::write(
        &script,
        "import os, sys, time\nlog, release, code = sys.argv[1:4]\nopen(log, 'a').write('run\\n')\n\
         end = time.time() + 120\nwhile not os.path.exists(release) and time.time() < end:\n    time.sleep(0.05)\n\
         sys.exit(int(code))\n",
    )
    .unwrap();
    let (log, release) = (dir.join("held_gate.log"), dir.join("held_gate.release"));
    let fwd = |p: &Path| p.to_str().unwrap().replace('\\', "/");
    let cfg = f.repo.path().join(".factory/config.toml");
    let mut s = std::fs::read_to_string(&cfg).unwrap();
    s.push_str(&format!(
        "\n[[gate]]\nname = \"held\"\ncmd = ['python', '{}', '{}', '{}', '{code}']\ntimeout_s = {timeout_s}\n",
        fwd(&script),
        fwd(&log),
        fwd(&release)
    ));
    std::fs::write(&cfg, s).unwrap();
    (log, release)
}

/// Runs `klobuk <args>` over a finished worker, does `meanwhile` once the gate is running, then
/// releases the gate (unless `release` is `None`) and returns what the command printed.
fn during_gates(
    f: &F,
    args: &[&str],
    log: &Path,
    release: Option<&Path>,
    meanwhile: impl FnOnce(),
) -> std::process::Output {
    let child = common::klobuk_at(f.repo.path(), f.repo.path())
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    while gate_runs(log) == 0 {
        assert!(std::time::Instant::now() < deadline, "the gate never started");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    meanwhile();
    if let Some(release) = release {
        std::fs::write(release, "").unwrap();
    }
    child.wait_with_output().unwrap()
}

/// The issue as `issue show` prints it: status and claim.
fn issue_json(f: &F) -> serde_json::Value {
    f.repo.ok(&["issue", "show", &f.issue])["issue"].clone()
}

fn fix_events(f: &F) -> usize {
    store(f)
        .events_since(0, 10_000)
        .unwrap()
        .iter()
        .filter(|e| e.kind.starts_with("fix."))
        .count()
}

/// `run verify` over a gate that ends with `code` (never, when `release` is false), aborted meanwhile.
fn abort_during_verify(code: i32, timeout_s: u64, release: bool) {
    let f = setup();
    let (log, release_file) = held_gate(&f, code, timeout_s);
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let mut left = serde_json::Value::Null;
    let out = during_gates(
        &f,
        &["run", "verify", &f.issue, "--json"],
        &log,
        release.then_some(release_file.as_path()),
        || {
            f.repo.ok(&["run", "abort", &f.issue]);
            left = issue_json(&f);
        },
    );
    let res: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(3), "{res}");
    assert_eq!(res["error"]["code"], "conflict", "{res}");
    let msg = res["error"]["message"].as_str().unwrap();
    assert!(msg.contains("changed while it was verified"), "{msg}");
    assert!(msg.contains("aborted"), "{msg}");
    assert_eq!(active_run(&f).state, RunState::Aborted);
    assert!(store(&f).merge_queue().unwrap().is_empty());
    assert_eq!(gate_runs(&log), 1, "no second gate run");
    assert_eq!(rerun_events(&f), 0);
    assert_eq!(fix_events(&f), 0, "not sent back");
    assert_eq!(blockers(&f), 0);
    assert_eq!(issue_json(&f), left);
}

#[test]
fn an_abort_during_verify_wins_over_passing_gates() {
    abort_during_verify(0, 120, true);
}

#[test]
fn an_abort_during_verify_wins_over_a_failed_gate() {
    abort_during_verify(2, 120, true);
}

#[test]
fn an_abort_during_verify_wins_over_a_timed_out_gate() {
    abort_during_verify(0, 20, false);
}

#[test]
fn a_new_run_started_during_verify_is_left_alone() {
    let f = setup();
    let (log, release) = held_gate(&f, 0, 120);
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let old = active_run(&f).id;
    let out = during_gates(&f, &["run", "verify", &f.issue], &log, Some(&release), || {
        f.repo.ok(&["run", "abort", &f.issue]);
        // the abort of a finished run leaves the issue `in-review`: the owner makes it ready first
        store(&f)
            .set_status(&f.issue.parse().unwrap(), Status::Ready, "human")
            .unwrap();
        f.repo.ok(&["run", "start", &f.issue]);
    });
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{text}");
    assert!(text.contains("changed while it was verified"), "{text}");
    assert!(text.contains("`aborted`"), "{text}");
    let new = active_run(&f);
    assert_ne!(new.id, old);
    assert_eq!(new.state, RunState::Working);
    assert_eq!(store(&f).get_run(&old).unwrap().unwrap().state, RunState::Aborted);
    assert!(store(&f).merge_queue().unwrap().is_empty());
    assert_eq!(issue_status(&f), "in-progress");
}

#[test]
fn an_abort_during_the_gates_of_watch_once_is_not_overwritten() {
    let f = setup();
    let (log, release) = held_gate(&f, 0, 120);
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);
    let out = during_gates(
        &f,
        &["run", "watch", "--once", "--json"],
        &log,
        Some(&release),
        || {
            f.repo.ok(&["run", "abort", &f.issue]);
        },
    );
    let res: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(0), "{res}");
    assert!(
        res["result"]["transitions"].as_array().unwrap().is_empty(),
        "{res}"
    );
    assert_eq!(active_run(&f).state, RunState::Aborted);
    assert!(store(&f).merge_queue().unwrap().is_empty());
}

/// The `Stop` hook as the session runs it, naming the scheduled wake-ups `crons`.
fn turn_ends(f: &F, crons: serde_json::Value) {
    let input = serde_json::json!({
        "session_id": "sess-1", "hook_event_name": "Stop", "stop_hook_active": true,
        "last_assistant_message": "waiting", "background_tasks": [], "session_crons": crons
    });
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_klobuk"))
        .args(["hook", "stop"])
        .current_dir(wt(f))
        .env("KLOBUK_RUN", active_run(f).id)
        .env_remove("KLOBUK_ISSUE")
        .env(
            common::ENV_PRIVATE_FILE,
            f.repo.path().join("no-private-file.toml"),
        )
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), input.to_string().as_bytes()).unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
}

fn watch_an_agent_that_is(f: &F, state: &str) -> RunState {
    fake(f)
        .script(serde_json::json!({ "info": [{ "state": state }] }))
        .unwrap();
    f.repo.ok(&["run", "watch", "--once"]);
    active_run(f).state
}

#[test]
fn a_first_attempt_that_ends_its_turn_without_finishing_is_stalled_and_can_still_finish() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(
        watch_an_agent_that_is(&f, "idle"),
        RunState::Working,
        "no turn has ended"
    );

    let wakeup = serde_json::json!([{ "id": "c1", "schedule": "30 9 * * *", "recurring": false,
        "prompt": "look again" }]);
    turn_ends(&f, wakeup);
    assert_eq!(watch_an_agent_that_is(&f, "idle"), RunState::Working);

    turn_ends(&f, serde_json::json!([]));
    assert_eq!(watch_an_agent_that_is(&f, "idle"), RunState::Stalled);
    assert_eq!(
        active_run(&f).exit_reason.as_deref(),
        Some("the worker ended its turn without finishing")
    );
    assert_eq!(watch_an_agent_that_is(&f, "working"), RunState::Working);
    assert_eq!(watch_an_agent_that_is(&f, "idle"), RunState::Stalled);

    commit_in(&wt(&f), "src/hello.rs", "pub fn hello() {}\n");
    let report = wt(&f).join(".factory/runs/asf-1/report.md");
    std::fs::create_dir_all(report.parent().unwrap()).unwrap();
    std::fs::write(&report, "# done\n").unwrap();
    f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "finish",
        &f.issue,
        "--report",
        report.to_str().unwrap(),
    ]);
    let issue = store(&f).get_issue(&f.issue.parse().unwrap()).unwrap().unwrap();
    assert_eq!(issue.status, Status::InReview);
}

#[test]
fn a_sent_back_worker_with_a_new_commit_is_not_finished_for_it_while_it_waits_for_its_own_work() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    commit_in(&wt(&f), "src/hello.rs", "pub fn hello() {}\n");
    let report = wt(&f).join(".factory/runs/asf-1/report.md");
    std::fs::create_dir_all(report.parent().unwrap()).unwrap();
    std::fs::write(&report, "# done\n").unwrap();
    f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "finish",
        &f.issue,
        "--report",
        report.to_str().unwrap(),
    ]);
    assert_eq!(watch_an_agent_that_is(&f, "idle"), RunState::Succeeded);
    f.repo.ok(&["merge", "skip", &f.issue]);
    f.repo.ok(&["run", "reply", &f.issue, "also say goodbye"]);
    commit_in(&wt(&f), "src/bye.rs", "pub fn bye() {}\n");
    let auto_finished = |f: &F| {
        let events = store(f).events_since(0, 1000).unwrap();
        events.iter().filter(|e| e.kind == "run.auto_finished").count()
    };

    let wakeup = serde_json::json!([{ "id": "c1", "schedule": "30 9 * * *", "recurring": false,
        "prompt": "look again" }]);
    turn_ends(&f, wakeup);
    assert_eq!(watch_an_agent_that_is(&f, "idle"), RunState::Working);
    let issue = store(&f).get_issue(&f.issue.parse().unwrap()).unwrap().unwrap();
    assert_eq!(issue.status, Status::InProgress);
    assert_eq!(auto_finished(&f), 0);

    turn_ends(&f, serde_json::json!([]));
    assert_eq!(watch_an_agent_that_is(&f, "idle"), RunState::Succeeded);
    assert_eq!(auto_finished(&f), 1);
}

// ---- run report -------------------------------------------------------------------------------

/// The path `klobuk run report … --path` prints.
fn report_location(f: &F, extra: &[&str]) -> PathBuf {
    let mut args = vec!["run", "report", f.issue.as_str(), "--path"];
    args.extend_from_slice(extra);
    let out = f.repo.klobuk().args(&args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    PathBuf::from(String::from_utf8(out.stdout).unwrap().trim_end())
}

#[test]
fn run_report_and_run_show_say_plainly_that_nothing_was_archived() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let (code, ecode, message) = f.repo.err(&["run", "report", &f.issue]);
    assert_eq!((code, ecode.as_str()), (1, "not_found"));
    assert_eq!(message, "no archived report for asf-1");
    assert_eq!(
        f.repo.ok(&["run", "report", &f.issue, "--list"]),
        serde_json::json!([])
    );
    let out = f
        .repo
        .klobuk()
        .args(["run", "report", &f.issue, "--list"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim_end(),
        "nothing archived for asf-1"
    );

    // finished but not verified yet: the report is still only in the worktree
    worker_finishes(&f);
    let show = f.repo.ok(&["run", "show", &f.issue]);
    assert_eq!(show["run"]["report_path"], serde_json::Value::Null, "{show}");
    let out = f.repo.klobuk().args(["run", "show", &f.issue]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("report: none archived for attempt 1"), "{text}");

    let (code, ecode, _) = f.repo.err(&["run", "report", "asf-9"]);
    assert_eq!((code, ecode.as_str()), (1, "not_found"));
}

#[test]
fn run_report_prints_the_newest_attempt_and_an_earlier_one_on_request() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let first = "# first\n\n## Open questions\n\n- zażółć?\n";
    worker_finishes_with(&f, first);
    let res = f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(res["to"], "failed", "{res}");

    let id: klobuk_core::IssueId = f.issue.parse().unwrap();
    let s = store(&f);
    if s.active_claims().unwrap().iter().any(|c| c.issue_id == id) {
        s.release(&id).unwrap();
    }
    s.set_status(&id, klobuk_core::Status::Ready, "human").unwrap();
    f.repo.ok(&["run", "start", &f.issue]);
    // until the second attempt is verified, the newest archived report is the first one
    assert_eq!(f.repo.ok(&["run", "report", &f.issue])["text"], first);

    commit_in(&wt(&f), "src/more.rs", "\n");
    let report = wt(&f).join(".factory/runs/asf-1/report.md");
    std::fs::write(&report, "# second\n").unwrap();
    f.repo.ok(&[
        "--lane",
        &f.issue,
        "issue",
        "finish",
        &f.issue,
        "--report",
        report.to_str().unwrap(),
    ]);
    let res = f.repo.ok(&["run", "verify", &f.issue]);
    assert_eq!(res["to"], "succeeded", "{res}");

    let newest = f.repo.ok(&["run", "report", &f.issue]);
    assert_eq!(newest["attempt"], 2, "{newest}");
    assert_eq!(newest["kind"], "report");
    assert_eq!(newest["run_id"], active_run(&f).id);
    assert_eq!(newest["text"], "# second\n");
    let earlier = f.repo.ok(&["run", "report", &f.issue, "--attempt", "1"]);
    assert_eq!(earlier["text"], first);
    let out = f
        .repo
        .klobuk()
        .args(["run", "report", &f.issue, "--attempt", "1"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(out.stdout).unwrap(), first);
    assert_eq!(
        std::fs::read_to_string(report_location(&f, &["--attempt", "1"])).unwrap(),
        first
    );
    assert_eq!(
        std::fs::read_to_string(report_location(&f, &[])).unwrap(),
        "# second\n"
    );

    let list = f.repo.ok(&["run", "report", &f.issue, "--list"]);
    let list = list.as_array().unwrap();
    let seen: Vec<_> = list
        .iter()
        .map(|e| (e["attempt"].as_i64().unwrap(), e["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(seen, [(1, "report"), (2, "report")]);
    assert!(list.iter().all(|e| e["time"].as_str().unwrap().ends_with('Z')));

    let (code, ecode, message) = f.repo.err(&["run", "report", &f.issue, "--attempt", "3"]);
    assert_eq!((code, ecode.as_str()), (1, "not_found"));
    assert_eq!(
        message,
        "no archived report for attempt 3 of asf-1; `klobuk run report asf-1 --list` shows what is archived"
    );
    let (code, _, _) = f.repo.err(&["run", "report", &f.issue, "--list", "--path"]);
    assert_eq!(code, 2);
}

#[test]
fn run_report_shows_control_characters_and_never_sends_them_to_the_terminal() {
    let f = setup();
    f.repo.ok(&["run", "start", &f.issue]);
    let raw = "# done\r\n\tzażółć\u{1b}]52;c;eHg=\u{7} \u{202e}end\r\n";
    worker_finishes_with(&f, raw);
    f.repo.ok(&["run", "verify", &f.issue]);
    let out = f
        .repo
        .klobuk()
        .args(["run", "report", &f.issue])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "# done\n\tzażółć‹U+001B›]52;c;eHg=‹U+0007› ‹U+202E›end\n"
    );
    // a script gets the report as it was written
    assert_eq!(f.repo.ok(&["run", "report", &f.issue])["text"], raw);
}

// ---- telemetry of the sessions ------------------------------------------------------------------

/// The environment of a loop that sends to a receiver with a key, as the exporter reads it.
const LOOP_ENV: [(&str, &str); 6] = [
    ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318/"),
    ("OTEL_EXPORTER_OTLP_HEADERS", "authorization=sekret-general"),
    ("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "authorization=sekret-traces"),
    (
        "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
        "authorization=sekret-metrics",
    ),
    ("OTEL_EXPORTER_OTLP_LOGS_HEADERS", "authorization=sekret-logs"),
    ("OTEL_RESOURCE_ATTRIBUTES", "deployment.environment=test"),
];

fn telemetry_on(f: &F, workers: &str) {
    f.repo.set_config("telemetry.enabled", "true");
    f.repo.set_config("telemetry.include_content", "true");
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    assert!(s.contains("workers = false"));
    std::fs::write(
        &cfg,
        s.replacen("workers = false", &format!("workers = {workers}"), 1),
    )
    .unwrap();
}

fn in_loop_env(f: &F, args: &[&str]) {
    let out = f.repo.klobuk().envs(LOOP_ENV).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "exit {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The variables of the `n`th workspace the runtime opened.
fn pane_env(f: &F, n: usize) -> BTreeMap<String, String> {
    let log = fake(f).log();
    let opened = log.iter().filter(|e| e.op == "open_workspace").nth(n).unwrap();
    opened.args["env"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kv| (kv[0].as_str().unwrap().into(), kv[1].as_str().unwrap().into()))
        .collect()
}

/// The `env` of the settings file a session of `lane` was started with.
fn settings_env(f: &F, lane: &str) -> BTreeMap<String, String> {
    let path = f
        .repo
        .path()
        .join(".worktrees")
        .join(lane)
        .join(".factory/runs")
        .join(lane)
        .join("settings.json");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    v["env"]
        .as_object()
        .map(|env| {
            env.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn assert_session_telemetry(env: &BTreeMap<String, String>, issue: &str, run: &str, role: &str) {
    let get = |k: &str| env.get(k).map(String::as_str);
    assert_eq!(get("CLAUDE_CODE_ENABLE_TELEMETRY"), Some("1"));
    for (signal, path) in [("METRICS", "metrics"), ("LOGS", "logs")] {
        assert_eq!(get(&format!("OTEL_{signal}_EXPORTER")), Some("otlp"));
        assert_eq!(
            get(&format!("OTEL_EXPORTER_OTLP_{signal}_ENDPOINT")),
            Some(format!("http://127.0.0.1:4318/v1/{path}").as_str())
        );
        assert_eq!(
            get(&format!("OTEL_EXPORTER_OTLP_{signal}_PROTOCOL")),
            Some("http/protobuf")
        );
    }
    assert_eq!(get("OTEL_TRACES_EXPORTER"), Some("none"));
    let attributes = get("OTEL_RESOURCE_ATTRIBUTES").unwrap();
    let attributes: Vec<&str> = attributes.split(',').collect();
    for expected in [
        "deployment.environment=test".to_string(),
        format!("klobuk.issue={issue}"),
        format!("klobuk.run={run}"),
        "klobuk.run.attempt=1".to_string(),
        format!("klobuk.role={role}"),
    ] {
        assert!(attributes.contains(&expected.as_str()), "missing {expected}");
    }
    // no content, also with include_content on
    for name in [
        "OTEL_LOG_USER_PROMPTS",
        "OTEL_LOG_ASSISTANT_RESPONSES",
        "OTEL_LOG_TOOL_DETAILS",
        "OTEL_LOG_TOOL_CONTENT",
        "OTEL_LOG_RAW_API_BODIES",
    ] {
        assert_eq!(get(name), Some("0"), "{name}");
    }
    // every variable that can hold a key of the receiver is overridden with nothing
    for signal in ["", "METRICS_", "LOGS_", "TRACES_"] {
        for what in ["HEADERS", "CLIENT_KEY", "CLIENT_CERTIFICATE"] {
            let name = format!("OTEL_EXPORTER_OTLP_{signal}{what}");
            assert_eq!(get(&name), Some(""), "{name}");
        }
    }
    assert!(!env.values().any(|v| v.contains("sekret")));
}

#[test]
fn worker_and_reviewer_sessions_send_their_telemetry_without_a_key() {
    let f = setup();
    telemetry_on(&f, "true");
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(
        &cfg,
        s.replacen("[review]\nrequired = false", "[review]\nrequired = true", 1),
    )
    .unwrap();
    git(f.repo.path(), &["add", ".factory/config.toml"]);
    git(f.repo.path(), &["commit", "-q", "-m", "config"]);

    in_loop_env(&f, &["run", "start", &f.issue]);
    let run = active_run(&f);
    for env in [pane_env(&f, 0), settings_env(&f, &f.issue)] {
        assert_session_telemetry(&env, &f.issue, &run.id, "worker");
    }

    commit_in(&wt(&f), "src/greet.rs", "pub fn hello() {}\n");
    let report = wt(&f).join(".factory/runs").join(&f.issue).join("report.md");
    std::fs::write(&report, "# done\n").unwrap();
    let report = report.to_str().unwrap();
    f.repo.ok(&[
        "--lane", &f.issue, "issue", "finish", &f.issue, "--report", report,
    ]);
    f.repo.ok(&["run", "watch", "--once"]);
    in_loop_env(&f, &["merge", "tick", "--once"]);

    let review = store(&f)
        .list_issues(&IssueFilter {
            kind: Some(IssueType::Review),
            ..IssueFilter::default()
        })
        .unwrap()
        .pop()
        .expect("a review issue");
    let rrun = store(&f).runs(Some(&review.id), false).unwrap().pop().unwrap();
    // the reviewer's cost belongs to the issue it reviews
    for env in [pane_env(&f, 1), settings_env(&f, review.id.as_str())] {
        assert_session_telemetry(&env, &f.issue, &rrun.id, "reviewer");
    }
    // what a reviewer's settings held before stays
    assert_eq!(
        settings_env(&f, review.id.as_str())["CLAUDE_CODE_ENABLE_TASKS"],
        "1"
    );
}

#[test]
fn without_both_switches_a_session_gets_no_telemetry_and_no_key() {
    // telemetry off altogether, and on for the loop only
    for enabled in [false, true] {
        let f = setup();
        if enabled {
            telemetry_on(&f, "false");
        }
        in_loop_env(&f, &["run", "start", &f.issue]);
        // the pane takes the rest from the runtime's server, which may hold the key of a receiver
        let mut pane = pane_env(&f, 0);
        for signal in ["", "METRICS_", "LOGS_", "TRACES_"] {
            for what in ["HEADERS", "CLIENT_KEY", "CLIENT_CERTIFICATE"] {
                let name = format!("OTEL_EXPORTER_OTLP_{signal}{what}");
                assert_eq!(pane.remove(&name).as_deref(), Some(""), "{name}");
            }
        }
        let rest: Vec<String> = pane.into_keys().collect();
        assert_eq!(rest, ["KLOBUK_ISSUE", "KLOBUK_RUN"], "enabled: {enabled}");
        assert!(settings_env(&f, &f.issue).is_empty(), "enabled: {enabled}");
    }
}

// ---- a start that was cut off ----------------------------------------------------------------------

/// A process of `klobuk` that waits for an agent which never comes up; killed when dropped.
struct Starter(std::process::Child);

impl Starter {
    /// Spawns `args` and returns once it has asked for the agent, its `calls`th such call of the test.
    fn spawn(f: &F, args: &[&str], calls: usize) -> Starter {
        fake(f)
            .script(serde_json::json!({ "start_agent": [{ "error": "timeout" }] }))
            .unwrap();
        let child = f
            .repo
            .klobuk()
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let starter = Starter(child);
        let deadline = Instant::now() + Duration::from_secs(240);
        while ops(f).iter().filter(|op| *op == "start_agent").count() < calls {
            assert!(Instant::now() < deadline, "timed out waiting for the start");
            std::thread::sleep(Duration::from_millis(50));
        }
        starter
    }
}

impl Drop for Starter {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A start window no test waits out.
fn long_start_window(f: &F) {
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    let long = s.replace(
        "auto_trust = true",
        "start_timeout_ms = 600000\nauto_trust = true",
    );
    assert_ne!(long, s, "the config template has the trust switch");
    std::fs::write(&cfg, long).unwrap();
    git(f.repo.path(), &["add", ".factory/config.toml"]);
    git(f.repo.path(), &["commit", "-q", "-m", "config"]);
}

fn status(f: &F, id: &str) -> Status {
    store(f).get_issue(&id.parse().unwrap()).unwrap().unwrap().status
}

const CUT_OFF: &str =
    "the start was cut off before the session was up; it can be started again from its branch";

#[test]
fn a_start_of_a_living_process_is_left_alone_and_one_of_a_dead_process_is_ended() {
    let f = setup();
    long_start_window(&f);
    let starter = Starter::spawn(&f, &["run", "start", &f.issue], 1);

    f.repo.ok(&["run", "watch"]);
    assert_eq!(active_run(&f).state, RunState::Starting, "its starter lives");
    assert_eq!(status(&f, &f.issue), Status::InProgress);
    let (code, _, msg) = f.repo.err(&["run", "start", &f.issue]);
    assert_eq!(code, 3, "{msg}");

    drop(starter);
    // nothing written in the file counts, so the id of a living process (the one of the dead starter,
    // given out again) does not make the start look alive
    let lock = f
        .repo
        .path()
        .join(".factory/runs")
        .join(format!("start-{}.lock", f.issue));
    std::fs::write(&lock, std::process::id().to_string()).unwrap();
    f.repo.ok(&["run", "watch"]);

    let run = active_run(&f);
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(run.exit_reason.as_deref(), Some(CUT_OFF));
    assert_eq!(status(&f, &f.issue), Status::Ready);
    assert!(store(&f).active_claims().unwrap().is_empty());
    assert!(fake(&f).open_workspaces().is_empty());

    // and a new attempt starts
    fake(&f)
        .script(serde_json::json!({ "start_agent": [{}] }))
        .unwrap();
    let again = f.repo.ok(&["run", "start", &f.issue]);
    assert_eq!(again["run"]["state"], "working");
    assert_eq!(again["run"]["attempt"], 2);
}

#[test]
fn a_claim_of_a_start_that_never_made_its_run_is_released_and_a_claim_by_hand_is_not() {
    let f = setup();
    let claim = |note: Option<&str>| {
        store(&f)
            .claim(
                &f.issue.parse().unwrap(),
                &NewClaim {
                    worker: f.issue.clone(),
                    run_id: None,
                    worktree: None,
                    branch: None,
                    note: note.map(str::to_string),
                },
            )
            .unwrap();
    };
    claim(None);
    f.repo.ok(&["run", "watch"]);
    assert_eq!(status(&f, &f.issue), Status::InProgress, "claimed by hand");

    store(&f).release(&f.issue.parse().unwrap()).unwrap();
    claim(Some("klobuk run start"));
    f.repo.ok(&["run", "watch"]);
    assert_eq!(status(&f, &f.issue), Status::Ready);
    assert!(store(&f).active_claims().unwrap().is_empty());
    let events = store(&f).events_since(0, 1_000).unwrap();
    assert_eq!(events.iter().filter(|e| e.kind == "start.cut_off").count(), 1);
}

#[test]
fn a_reviewer_whose_start_was_cut_off_is_replaced_by_a_fresh_one() {
    let f = setup();
    long_start_window(&f);
    let cfg = f.repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg).unwrap();
    let on = s.replacen("[review]\nrequired = false", "[review]\nrequired = true", 1);
    assert_ne!(on, s, "the config template has the review switch");
    std::fs::write(&cfg, on).unwrap();
    git(f.repo.path(), &["add", ".factory/config.toml"]);
    git(f.repo.path(), &["commit", "-q", "-m", "review"]);
    f.repo.ok(&["run", "start", &f.issue]);
    worker_finishes(&f);

    let starter = Starter::spawn(&f, &["serve", "--once"], 2);
    drop(starter);
    fake(&f)
        .script(serde_json::json!({ "start_agent": [{}] }))
        .unwrap();
    f.repo.ok(&["serve", "--once"]);

    let runs = store(&f).runs(None, false).unwrap();
    let reviewers: Vec<RunState> = runs
        .iter()
        .filter(|r| r.issue_id.to_string() != f.issue)
        .map(|r| r.state)
        .collect();
    assert_eq!(reviewers, [RunState::Failed, RunState::Working]);
}

#[test]
fn a_cut_off_start_waits_for_a_runtime_that_can_tell_its_workspaces() {
    let f = setup();
    long_start_window(&f);
    drop(Starter::spawn(&f, &["run", "start", &f.issue], 1));
    fake(&f)
        .script(serde_json::json!({ "workspaces_of": [{ "error": "no server" }] }))
        .unwrap();

    f.repo.ok(&["run", "watch"]);
    assert_eq!(
        active_run(&f).state,
        RunState::Starting,
        "its pane may still be there"
    );
    assert_eq!(status(&f, &f.issue), Status::InProgress);

    f.repo.ok(&["run", "watch"]);
    assert_eq!(active_run(&f).state, RunState::Failed);
    assert!(fake(&f).open_workspaces().is_empty());
}

#[test]
fn a_cut_off_start_closes_only_its_own_workspaces_that_run_nothing_but_a_shell() {
    let f = setup();
    long_start_window(&f);
    drop(Starter::spawn(&f, &["run", "start", &f.issue], 1));
    let open = |label: &str, cwd: PathBuf| {
        fake(&f)
            .open_workspace(&OpenWorkspace {
                cwd,
                label: label.into(),
                env: Vec::new(),
            })
            .unwrap()
    };
    let own = format!("{} add greeting", f.issue);
    // one whose ids never reached the run
    open(&own, wt(&f));
    let other_label = open(&format!("{} notes", f.issue), wt(&f));
    let other_folder = open(&own, f.repo.path().to_path_buf());
    let busy = open(&own, wt(&f));
    fake(&f).run_in(&busy.pane_id, &["vim", "notes.txt"]).unwrap();
    let script = open(&own, wt(&f));
    fake(&f)
        .run_in(&script.pane_id, &["pwsh", "-File", "watch.ps1"])
        .unwrap();

    f.repo.ok(&["run", "watch"]);

    assert_eq!(active_run(&f).state, RunState::Failed);
    let kept = [other_label, other_folder, busy.clone(), script.clone()].map(|w| w.workspace_id);
    assert_eq!(fake(&f).open_workspaces(), kept);
    let left: Vec<String> = store(&f)
        .events_since(0, 1_000)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "workspace.left_open")
        .map(|e| e.payload["workspace_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(left, [busy.workspace_id, script.workspace_id]);
}

#[test]
fn a_cut_off_start_whose_agent_is_up_waits_until_its_session_can_be_closed() {
    let f = setup();
    long_start_window(&f);
    drop(Starter::spawn(&f, &["run", "start", &f.issue], 1));
    fake(&f)
        .script(serde_json::json!({ "close_workspace": [{ "error": "no answer" }] }))
        .unwrap();

    f.repo.ok(&["run", "watch"]);
    assert_eq!(active_run(&f).state, RunState::Starting, "its claude still runs");
    assert_eq!(status(&f, &f.issue), Status::InProgress);
    assert_eq!(store(&f).active_claims().unwrap().len(), 1);
    assert_eq!(fake(&f).open_workspaces().len(), 1);

    f.repo.ok(&["run", "watch"]);
    assert_eq!(active_run(&f).state, RunState::Failed);
    assert_eq!(status(&f, &f.issue), Status::Ready);
    assert!(fake(&f).open_workspaces().is_empty());
}
