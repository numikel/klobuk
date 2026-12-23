//! What the `klobuk` command does on its storage and JSON libraries, pinned so that updating them
//! cannot change it unnoticed.

mod common;

use std::io::Write;
use std::process::Stdio;

use common::Repo;
use klobuk_core::*;
use klobuk_store::SqliteStore;
use serde_json::{json, Value};

#[test]
fn a_file_that_is_not_a_database_is_refused_and_left_alone() {
    let repo = Repo::initialised();
    let db = repo.path().join(".factory/factory.db");
    for side in ["factory.db-wal", "factory.db-shm"] {
        let _ = std::fs::remove_file(db.with_file_name(side));
    }
    let garbage = "this is a shopping list, not a database\n".repeat(200);
    std::fs::write(&db, &garbage).unwrap();

    let out = repo.klobuk().args(["issue", "list", "--json"]).output().unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    // no assertion message prints the output: it names paths under the temp directory
    assert!(!stderr.contains("panicked"), "panicked");
    assert_eq!(out.status.code(), Some(1));
    let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(envelope["ok"], Value::Bool(false));
    assert!(envelope["error"]["code"].is_string());
    assert!(envelope["error"]["message"].is_string());
    assert!(
        std::fs::read(&db).unwrap() == garbage.as_bytes(),
        "the file was changed"
    );
}

/// `levels` arrays and objects inside one another, the outer object and `tool_input` among them.
/// The edit is out of scope, so a hook that reads the input answers with a refusal.
fn edit_input(file: &str, levels: usize) -> String {
    let arrays = levels - 2;
    format!(
        r#"{{"tool_name":"Edit","tool_input":{{"file_path":{},"extra":{}{}}}}}"#,
        json!(file),
        "[".repeat(arrays),
        "]".repeat(arrays)
    )
}

#[test]
fn deeply_nested_hook_input_is_an_error_not_a_crash() {
    let repo = Repo::initialised();
    let id = repo.create_issue("scoped", &["--ready", "--scope", "src/**"]);
    let worktree = format!(".worktrees/{id}");
    std::fs::create_dir_all(repo.path().join(&worktree)).unwrap();
    let store = SqliteStore::open(&repo.path().join(".factory/factory.db")).unwrap();
    let run = store
        .create_run(&NewRun {
            issue_id: id.parse().unwrap(),
            runtime: "fake".into(),
            worktree: worktree.clone(),
            branch: format!("feat/{id}"),
            base_sha: "base".into(),
            budget_usd: Some(1.0),
        })
        .unwrap();
    let file = repo.path().join(&worktree).join("outside-scope.txt");
    let file = file.to_str().unwrap();

    let hook = |levels: usize| {
        let mut child = repo
            .klobuk()
            .args(["hook", "pre-tool"])
            .env("KLOBUK_RUN", &run.id)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(edit_input(file, levels).as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // no assertion message prints the output: the refusal names paths under the temp directory
    let (code, stdout, _) = hook(100);
    assert_eq!(code, Some(0));
    let decision: Value = serde_json::from_str(stdout.trim()).expect("100 levels are read");
    assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny");

    // a hook never fails its session: the error goes to stderr and no decision is printed
    let (code, stdout, stderr) = hook(200);
    assert_eq!(code, Some(0), "an ordinary error, not a crash");
    assert!(stdout.trim().is_empty(), "no decision for input that is not read");
    assert!(
        stderr.contains("hook stdin is not JSON") && stderr.contains("recursion limit"),
        "not the depth-limit error"
    );
    assert!(!stderr.contains("panicked"), "panicked");
}
