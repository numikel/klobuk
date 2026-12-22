#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use assert_cmd::prelude::*;
use serde_json::Value;
use tempfile::TempDir;

/// The variable that replaces the location of the private watch-list file.
pub const ENV_PRIVATE_FILE: &str = "KLOBUK_PRIVATE_FILE";
/// The variable that names the program of the usage probe, or `off`.
pub const ENV_PROBE: &str = "KLOBUK_USAGE_PROBE";

/// A temporary git repository (no spaces in path) with `klobuk` available.
pub struct Repo {
    pub dir: TempDir,
}

impl Repo {
    pub fn new() -> Repo {
        let dir = tempfile::Builder::new().prefix("klobuk-test-").tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        git(dir.path(), &["config", "user.email", "t@example.com"]);
        git(dir.path(), &["config", "user.name", "t"]);
        git(dir.path(), &["config", "core.autocrlf", "false"]);
        std::fs::write(dir.path().join("README.txt"), "hi\n").unwrap();
        git(dir.path(), &["add", "README.txt"]);
        git(dir.path(), &["commit", "-q", "-m", "init"]);
        Repo { dir }
    }

    /// Initialised with `klobuk repo init --prefix asf`: the fixtures name issues `asf-N`.
    pub fn initialised() -> Repo {
        let r = Repo::new();
        r.klobuk()
            .args(["repo", "init", "--prefix", "asf"])
            .assert()
            .success();
        r
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    pub fn klobuk(&self) -> Command {
        self.klobuk_in(self.path())
    }

    pub fn klobuk_in(&self, cwd: &Path) -> Command {
        klobuk_at(cwd, self.path())
    }

    /// Like `klobuk()` but with the private file at `file` (the override variable, as in production).
    pub fn klobuk_private(&self, file: &Path) -> Command {
        let mut c = self.klobuk();
        c.env(ENV_PRIVATE_FILE, file);
        c
    }

    /// Runs `klobuk <args> --json` and returns the parsed envelope and exit code.
    pub fn json(&self, args: &[&str]) -> (Value, i32) {
        self.json_in(self.path(), args)
    }

    pub fn json_in(&self, cwd: &Path, args: &[&str]) -> (Value, i32) {
        let out = self.klobuk_in(cwd).args(args).arg("--json").output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let v: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!(
                "not json: {e}\nstdout: {stdout}\nstderr: {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (v, out.status.code().unwrap_or(-1))
    }

    /// Like `json` but asserts `ok:true` and returns `result`.
    pub fn ok(&self, args: &[&str]) -> Value {
        let (v, code) = self.json(args);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["ok"], Value::Bool(true), "{v}");
        v["result"].clone()
    }

    /// Like `json` but asserts failure and returns `(code, error.code, error.message)`.
    pub fn err(&self, args: &[&str]) -> (i32, String, String) {
        let (v, code) = self.json(args);
        assert_eq!(v["ok"], Value::Bool(false), "{v}");
        (
            code,
            v["error"]["code"].as_str().unwrap().to_string(),
            v["error"]["message"].as_str().unwrap().to_string(),
        )
    }

    pub fn create_issue(&self, title: &str, extra: &[&str]) -> String {
        let mut args = vec!["issue", "create", "--title", title];
        args.extend_from_slice(extra);
        self.ok(&args)["id"].as_str().unwrap().to_string()
    }

    pub fn worktree(&self, id: &str) -> PathBuf {
        let wt = self.path().join(".worktrees").join(id);
        git(
            self.path(),
            &[
                "worktree",
                "add",
                "-q",
                wt.to_str().unwrap(),
                "-b",
                &format!("feat/{id}"),
            ],
        );
        wt
    }
}

/// Sets `[worker] questions` of the repository at `root` to `mode` (`klobuk` or `dialog`).
pub fn set_questions(root: &Path, mode: &str) {
    let cfg = root.join(".factory/config.toml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    let line = text
        .lines()
        .find(|l| l.starts_with("questions = "))
        .expect("the config template sets `questions`");
    let text = text.replace(line, &format!("questions = \"{mode}\""));
    std::fs::write(&cfg, text).unwrap();
}

/// A `klobuk` command that runs in `cwd` and cannot see the real user: no worker variables, the
/// private file pointed at a file under `root` that does not exist, and no account variables. So no
/// test reads a real private file or watches the real account name; a test that needs either sets it
/// again on the command it gets. Use it for every command a test spawns by hand (threads, `'static`
/// closures) instead of `Command::new(env!("CARGO_BIN_EXE_klobuk"))`.
pub fn klobuk_at(cwd: &Path, root: &Path) -> Command {
    let mut c = Command::cargo_bin("klobuk").unwrap();
    c.current_dir(cwd);
    c.env_remove("KLOBUK_ISSUE");
    c.env_remove("KLOBUK_RUN");
    c.env_remove("KLOBUK_LANE");
    c.env(ENV_PRIVATE_FILE, root.join("no-private-file.toml"));
    // `serve` must never ask the real `claude` for the account's limits
    c.env(ENV_PROBE, "off");
    for account in ["USERNAME", "USER", "LOGNAME"] {
        c.env_remove(account);
    }
    c
}

/// Asserts that a path printed by `klobuk` and a path built from the temp directory name the same
/// existing file or directory. It compares what both resolve to, not their spelling: `TEMP` can hold
/// the 8.3 short form (`RUNNER~1`) while git, and so `klobuk`, reports the long form. The messages
/// carry neither path: the temp directory can lie under the home directory.
#[track_caller]
pub fn assert_same_path(printed: &str, expected: &Path) {
    let resolve = |p: &Path, which: &str| {
        std::fs::canonicalize(p).unwrap_or_else(|e| panic!("cannot resolve the {which} path: {e}"))
    };
    assert!(
        resolve(Path::new(printed), "printed") == resolve(expected, "expected"),
        "the printed path does not name the expected file or directory"
    );
}

/// Runs `git` in `cwd` and fails the test when it exits non-zero. The message carries no arguments
/// (they can be an identity or a path); `#[track_caller]` makes the panic point at the calling line.
#[track_caller]
pub fn git(cwd: &Path, args: &[&str]) {
    let st = Command::new("git").args(args).current_dir(cwd).status().unwrap();
    assert!(
        st.success(),
        "a git call failed (see the source location of this panic for which one)"
    );
}
