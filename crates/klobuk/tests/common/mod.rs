#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use assert_cmd::prelude::*;
use klobuk_core::config_edit::{change_event, lookup, set_key};
use klobuk_core::{
    Acceptance, Config, ExportOpts, IssueStore, IssueType, NewIssue, Status, LANE_ORCHESTRATOR,
};
use klobuk_store::SqliteStore;
use serde_json::Value;
use tempfile::TempDir;

/// The variable that replaces the location of the private watch-list file.
pub const ENV_PRIVATE_FILE: &str = "KLOBUK_PRIVATE_FILE";
/// The variable that names the program of the usage probe, or `off`.
pub const ENV_PROBE: &str = "KLOBUK_USAGE_PROBE";
/// The variable that names the address asked for the latest release, or `off`.
pub const ENV_UPDATE_URL: &str = "KLOBUK_UPDATE_URL";

/// What `repo init` adds to `.gitignore` and `.git/info/exclude` (a copy: the program is a binary
/// crate; `cli_fixture.rs` compares the two).
const IGNORE_LINES: &[&str] = &[
    ".factory/factory.db",
    ".factory/factory.db-wal",
    ".factory/factory.db-shm",
    ".factory/runs/",
    ".factory/plan/",
    ".worktrees/",
    "CLAUDE.local.md",
    ".claude/settings.local.json",
];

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

    /// As `klobuk repo init --prefix asf` leaves it (the fixtures name issues `asf-N`), written
    /// without starting the program. A test about `repo init` itself runs the command.
    pub fn initialised() -> Repo {
        let r = Repo::new();
        let root = git_output(
            r.path(),
            &["rev-parse", "--path-format=absolute", "--show-toplevel"],
        );
        std::fs::create_dir_all(r.path().join(".factory")).unwrap();
        let config = Config::default_toml_with_prefix("asf").replace("\r\n", "\n");
        std::fs::write(r.path().join(".factory/config.toml"), config).unwrap();
        r.store().init_repo(&root, "asf", "main").unwrap();
        ignore(&r.path().join(".gitignore"));
        ignore(&r.path().join(".git/info/exclude"));
        r
    }

    /// The store of this repository. Drop it before a step that expects nobody to hold the database.
    pub fn store(&self) -> SqliteStore {
        SqliteStore::open(&self.path().join(".factory/factory.db")).unwrap()
    }

    fn config(&self) -> Config {
        let raw = std::fs::read_to_string(self.path().join(".factory/config.toml")).unwrap();
        Config::from_toml(raw.trim_start_matches('\u{feff}')).unwrap()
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

    /// As `klobuk issue create --title <title> <extra>` run at the repository root leaves it (the
    /// store and the automatic export), written without starting the program. `extra` takes the
    /// flags of the command. A test about `issue create` itself runs the command.
    pub fn create_issue(&self, title: &str, extra: &[&str]) -> String {
        let mut n = NewIssue {
            title: title.to_string(),
            body: String::new(),
            kind: IssueType::Task,
            status: Status::Backlog,
            priority: 2,
            parent_id: None,
            file_scope: Vec::new(),
            acceptance: Vec::new(),
            estimate: None,
            labels: Vec::new(),
            source: None,
            deps: Vec::new(),
        };
        let mut args = extra.iter();
        while let Some(&flag) = args.next() {
            if flag == "--ready" {
                n.status = Status::Ready;
                continue;
            }
            let value = args.next().expect("a flag without its value").to_string();
            match flag {
                "--body" => n.body = value,
                "--body-file" => {
                    let raw = std::fs::read_to_string(self.path().join(value)).unwrap();
                    n.body = raw.trim_start_matches('\u{feff}').replace("\r\n", "\n");
                }
                "--type" => n.kind = value.parse().unwrap(),
                "--priority" => n.priority = value.parse().unwrap(),
                "--parent" => n.parent_id = Some(value.parse().unwrap()),
                "--scope" => n.file_scope.push(value),
                "--accept" => n.acceptance.push(Acceptance {
                    text: value,
                    verify: None,
                    tick: None,
                }),
                "--estimate" => n.estimate = Some(value),
                "--label" => n.labels.push(value),
                "--source" => n.source = Some(value),
                "--dep" => n.deps.push(value.parse().unwrap()),
                other => panic!("the fixture does not know the flag {other}"),
            }
        }
        assert!(
            n.status == Status::Backlog || n.deps.is_empty(),
            "`issue create` refuses --ready with --dep"
        );
        let store = self.store();
        let id = store.create_issue(&n).unwrap().id.to_string();
        self.auto_export(&store);
        id
    }

    /// As `klobuk issue status <id> <status>` run at the repository root leaves it, written without
    /// starting the program. A test about `issue status` itself runs the command.
    pub fn set_status(&self, id: &str, status: &str) {
        let store = self.store();
        store
            .set_status(&id.parse().unwrap(), status.parse().unwrap(), LANE_ORCHESTRATOR)
            .unwrap();
        self.auto_export(&store);
    }

    /// The export the program rewrites after a command that changed an issue.
    /// Without the program's redaction of home paths and watched words: a test that reads the file
    /// for those lets a `klobuk` command write it.
    fn auto_export(&self, store: &SqliteStore) {
        let config = self.config();
        if !config.store.auto_export {
            return;
        }
        let mut out = Vec::new();
        let opts = ExportOpts {
            include_comments: config.store.export_comments,
        };
        store.export_jsonl(&mut out, &opts).unwrap();
        std::fs::write(self.path().join(".factory/issues.jsonl"), out).unwrap();
    }

    /// As `klobuk config set <key> <value>` run at the repository root leaves it (the file and the
    /// record of the change), written without starting the program.
    pub fn set_config(&self, key: &str, value: &str) {
        let path = self.path().join(".factory/config.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        let text = text.trim_start_matches('\u{feff}');
        let value_of = |config: Config| {
            let root = serde_json::to_value(config).unwrap();
            lookup(&root, key).cloned().unwrap_or(Value::Null)
        };
        let old = value_of(Config::from_toml(text).unwrap());
        let edited = set_key(text, key, value).unwrap();
        let new = value_of(Config::from_toml(&edited).unwrap());
        std::fs::write(&path, edited).unwrap();
        if let Some(event) = change_event(key, &old, &new, LANE_ORCHESTRATOR) {
            self.store().append_event(&event).unwrap();
        }
    }

    /// `klobuk issue create`, for a test about the command itself.
    pub fn create_issue_by_program(&self, title: &str, extra: &[&str]) -> String {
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

/// Appends the lines of `IGNORE_LINES` that `path` lacks, as `repo init` does.
fn ignore(path: &Path) {
    let mut out = std::fs::read_to_string(path).unwrap_or_default();
    let have: Vec<String> = out.lines().map(|l| l.trim().to_string()).collect();
    let missing: Vec<&&str> = IGNORE_LINES
        .iter()
        .filter(|l| !have.iter().any(|h| h == **l))
        .collect();
    if missing.is_empty() {
        return;
    }
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("# klobuk\n");
    }
    for line in missing {
        out.push_str(line);
        out.push('\n');
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, out.replace("\r\n", "\n")).unwrap();
}

/// The trimmed standard output of a `git` call that must succeed.
#[track_caller]
fn git_output(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(cwd).output().unwrap();
    assert!(out.status.success(), "a git call failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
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
/// private file pointed at a file under `root` that does not exist, no account variables and no
/// `OTEL_*` variables. So no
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
    // nor GitHub for the latest release
    c.env(ENV_UPDATE_URL, "off");
    for account in ["USERNAME", "USER", "LOGNAME"] {
        c.env_remove(account);
    }
    // the shell or the loop that runs the tests may export telemetry: a variable for one signal
    // would win over the general one a test sets
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().to_ascii_uppercase().starts_with("OTEL_") {
            c.env_remove(name);
        }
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

/// A local server in place of GitHub: every request is answered with the release `tag`. Returns the
/// address for `ENV_UPDATE_URL` and the number of requests so far.
pub fn release_server(tag: &str) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{BufRead, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/latest", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = requests.clone();
    let body = serde_json::json!({"tag_name": tag, "draft": false, "prerelease": false}).to_string();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut head = std::io::BufReader::new(&stream);
            let mut line = String::new();
            while head.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, requests)
}

/// What an earlier look left for `klobuk` run by `klobuk_at(.., root)`: `version` is the latest release.
pub fn found_release(root: &Path, version: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let state = serde_json::json!({"checked_at": now, "latest": version});
    std::fs::write(root.join("update-check.json"), state.to_string()).unwrap();
}
