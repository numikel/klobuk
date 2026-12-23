//! Is a newer release of klobuk out? At most once a day klobuk asks the public GitHub API for the
//! latest release; nothing is ever downloaded. The request carries the name and version of klobuk
//! and nothing else about the user, the machine or the project. The answer and the time of the
//! request are kept next to the usage reading, one file for all repositories of the user, so the
//! loop, the TUI and `repo doctor` share one look a day. Every failure is silent: the next try is a
//! day later.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

use crate::ctx::{limits_path, write_json};

/// The address asked in place of GitHub; `off` asks nothing. The tests set it.
pub const ENV_URL: &str = "KLOBUK_UPDATE_URL";

const LATEST: &str = "https://api.github.com/repos/numikel/klobuk/releases/latest";
const RELEASE_PAGE: &str = "https://github.com/numikel/klobuk/releases/tag/v";
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const STATE_FILE: &str = "update-check.json";
/// Locked while the state is read and written, never during the request.
const LOCK_FILE: &str = "update-check.lock";
/// How long `repo doctor` waits for its request.
pub const DOCTOR_TIMEOUT: Duration = Duration::from_secs(3);
const INTERVAL_S: i64 = 86_400;
/// The timeout of the client for a request nobody waits for: for the wait until the answer starts,
/// and then for each read of it.
const TIMEOUT: Duration = Duration::from_secs(10);
/// More than the answer of GitHub with long release notes.
const MAX_ANSWER: u64 = 1_000_000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    checked_at: i64,
    /// The version of the latest release, as the last good answer named it.
    latest: Option<String>,
}

/// A release newer than this program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Newer {
    pub version: String,
}

impl Newer {
    /// The page of the release, built from the version so that no text of an answer is shown.
    pub fn url(&self) -> String {
        format!("{RELEASE_PAGE}{}", self.version)
    }

    /// The one line the TUI and `repo doctor` show.
    pub fn line(&self) -> String {
        format!("new release {}: {}", self.version, self.url())
    }
}

/// Where the state is kept and what is asked.
#[derive(Debug, Clone)]
pub struct Source {
    state: PathBuf,
    url: String,
}

/// The source of this machine; `None` when no variable names the directory of the state or
/// [`ENV_URL`] says `off`.
pub fn source() -> Option<Source> {
    let url = std::env::var(ENV_URL).ok().filter(|v| !v.is_empty());
    if url.as_deref() == Some("off") {
        return None;
    }
    Some(Source {
        state: state_path()?,
        url: url.unwrap_or_else(|| LATEST.to_string()),
    })
}

/// Where the state is kept: next to the usage reading (so `KLOBUK_PRIVATE_FILE` moves it too).
fn state_path() -> Option<PathBuf> {
    limits_path().map(|p| p.with_file_name(STATE_FILE))
}

/// The look of the loop and the TUI: nothing when `updates.check` is off.
pub fn look_in_background(enabled: bool) {
    if let Some(source) = source().filter(|_| enabled) {
        // never waited for: a look cut off by the end of the program is made again a day later
        drop(source.refresh_in_background());
    }
}

/// The newer release an earlier look found; `None` when `updates.check` is off.
pub fn found(enabled: bool) -> Option<Newer> {
    state_path().filter(|_| enabled).and_then(|p| newer(&p))
}

fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

impl Source {
    /// Asks for the latest release when the last request is a day old, and keeps the answer. The
    /// caller waits `wait` at most: the request runs on a thread of its own, which is left behind
    /// when the time is up, because the timeout of the client limits neither a body that comes in
    /// small pieces nor a name lookup.
    pub fn refresh(&self, wait: Duration) {
        if !self.claim(now()) {
            return;
        }
        let source = self.clone();
        let (done, finished) = mpsc::channel();
        let look = std::thread::Builder::new()
            .name("update-check".into())
            .spawn(move || {
                source.look(wait);
                let _ = done.send(());
            });
        if look.is_ok() {
            // an error is the time being up, or a thread that died: nothing more to wait for
            let _ = finished.recv_timeout(wait);
        }
    }

    /// The look of [`Source::refresh`] that nobody waits for, for the loop and the TUI; `None` when
    /// no request is due, which costs one small read.
    pub fn refresh_in_background(&self) -> Option<JoinHandle<()>> {
        if !due(&read(&self.state), now()) {
            return None;
        }
        let source = self.clone();
        std::thread::Builder::new()
            .name("update-check".into())
            .spawn(move || {
                if source.claim(now()) {
                    source.look(TIMEOUT);
                }
            })
            .ok()
    }

    /// The request and the keeping of its answer; `timeout` is the one of the client.
    fn look(&self, timeout: Duration) {
        let Some(latest) = fetch(&self.url, timeout) else {
            return;
        };
        let Some(_lock) = lock(&self.state).filter(|file| file.lock().is_ok()) else {
            return;
        };
        let mut state = read(&self.state);
        state.latest = Some(latest);
        let _ = write_json(&self.state, &state);
    }

    /// Writes down that a request is made now. `false` when none is due, another process is at it or
    /// it cannot be written down, so that it would be made again and again.
    fn claim(&self, now: i64) -> bool {
        let Some(_lock) = lock(&self.state).filter(|file| file.try_lock().is_ok()) else {
            return false;
        };
        let mut state = read(&self.state);
        if !due(&state, now) {
            return false;
        }
        state.checked_at = now;
        write_json(&self.state, &state).is_ok()
    }
}

/// The lock file next to `state`, not locked yet; the lock ends when the file is closed.
fn lock(state: &Path) -> Option<File> {
    std::fs::create_dir_all(state.parent()?).ok()?;
    File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.with_file_name(LOCK_FILE))
        .ok()
}

/// The state on disk; the empty one when there is none or the file is broken.
fn read(path: &Path) -> State {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// A day after the last request. A time ahead of the clock counts as none.
fn due(state: &State, now: i64) -> bool {
    !(0..INTERVAL_S).contains(&now.saturating_sub(state.checked_at))
}

/// The version of the latest release at `url`; `None` for every failure and strange answer.
fn fetch(url: &str, timeout: Duration) -> Option<String> {
    let client = reqwest::blocking::Client::builder()
        .user_agent(concat!("klobuk/", env!("CARGO_PKG_VERSION")))
        .timeout(timeout)
        .build()
        .ok()?;
    let response = client.get(url).send().ok()?.error_for_status().ok()?;
    let mut body = Vec::new();
    response.take(MAX_ANSWER).read_to_end(&mut body).ok()?;
    let release: Value = serde_json::from_slice(&body).ok()?;
    if release["draft"].as_bool() != Some(false) || release["prerelease"].as_bool() != Some(false) {
        return None;
    }
    let version = release["tag_name"].as_str()?.strip_prefix('v')?;
    numbers(version).map(|_| version.to_string())
}

/// `1.2.3` as numbers; `None` for anything else, a pre-release suffix included.
fn numbers(version: &str) -> Option<[u64; 3]> {
    let mut parts = version.split('.');
    let mut next = || {
        let part = parts.next()?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let numbers = [next()?, next()?, next()?];
    parts.next().is_none().then_some(numbers)
}

/// The release the state at `state` knows of, when it is newer than this program.
pub fn newer(state: &Path) -> Option<Newer> {
    let version = read(state).latest?;
    (numbers(&version)? > numbers(CURRENT)?).then_some(Newer { version })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    const WAIT: Duration = Duration::from_secs(30);

    /// A local server that answers every request with `status` and `body` and keeps what was sent.
    fn serve(status: &'static str, body: String) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/latest", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let kept = requests.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                kept.lock().unwrap().push(String::from_utf8(head).unwrap());
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (url, requests)
    }

    /// The fields of a release as GitHub sends them that are read here.
    fn release(tag: &str, draft: bool, prerelease: bool) -> String {
        serde_json::json!({
            "html_url": "https://example.invalid/elsewhere",
            "tag_name": tag, "draft": draft, "prerelease": prerelease,
        })
        .to_string()
    }

    fn source_in(dir: &tempfile::TempDir, url: &str) -> Source {
        Source {
            state: dir.path().join("cfg").join(STATE_FILE),
            url: url.to_string(),
        }
    }

    fn after(status: &'static str, body: String) -> Option<Newer> {
        let dir = tempfile::tempdir().unwrap();
        let (url, requests) = serve(status, body);
        let source = source_in(&dir, &url);
        source.refresh(WAIT);
        assert_eq!(requests.lock().unwrap().len(), 1);
        newer(&source.state)
    }

    #[test]
    fn a_newer_release_is_named_with_the_link_to_its_page() {
        let found = after("200 OK", release("v99.0.1", false, false)).unwrap();
        assert_eq!(found.version, "99.0.1");
        assert_eq!(
            found.url(),
            "https://github.com/numikel/klobuk/releases/tag/v99.0.1"
        );
    }

    #[test]
    fn the_same_an_older_a_draft_a_pre_release_and_a_strange_answer_give_nothing() {
        for (status, body) in [
            ("200 OK", release(&format!("v{CURRENT}"), false, false)),
            ("200 OK", release("v0.0.9", false, false)),
            ("200 OK", release("v99.0.0", true, false)),
            ("200 OK", release("v99.0.0", false, true)),
            ("200 OK", release("v99.0.0-rc.1", false, false)),
            ("200 OK", release("v99.0", false, false)),
            ("200 OK", release("v99.0.0.1", false, false)),
            ("200 OK", release("v+99.0.0", false, false)),
            ("200 OK", release("v99.0.0\u{1b}[2J", false, false)),
            ("200 OK", r#"{"tag_name":"v99.0.0"}"#.to_string()),
            ("200 OK", "<html>".to_string()),
            ("200 OK", "[]".to_string()),
            (
                "200 OK",
                " ".repeat(MAX_ANSWER as usize) + &release("v99.0.0", false, false),
            ),
            ("403 Forbidden", release("v99.0.0", false, false)),
            ("429 Too Many Requests", String::new()),
        ] {
            let shown = body.chars().take(80).collect::<String>();
            assert_eq!(after(status, body), None, "{status} {shown:?}");
        }
    }

    #[test]
    fn the_request_carries_the_name_and_version_of_klobuk_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let (url, requests) = serve("200 OK", release("v99.0.0", false, false));
        source_in(&dir, &url).refresh(WAIT);
        let sent = requests.lock().unwrap()[0].to_lowercase();
        let mut lines: Vec<&str> = sent.trim_end().lines().skip(1).collect();
        lines.sort_unstable();
        let host = url.trim_start_matches("http://").trim_end_matches("/latest");
        assert_eq!(
            lines,
            [
                "accept: */*".to_string(),
                format!("host: {host}"),
                format!("user-agent: klobuk/{CURRENT}"),
            ]
        );
        assert!(sent.starts_with("get /latest http/1.1\r\n"), "{sent}");
    }

    #[test]
    fn one_request_a_day_whoever_asks_and_after_a_failure_too() {
        let dir = tempfile::tempdir().unwrap();
        let (url, requests) = serve("500 Internal Server Error", String::new());
        let source = source_in(&dir, &url);
        let count = || requests.lock().unwrap().len();
        // the loop, the TUI and `repo doctor` at the same moment
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| source.refresh(WAIT));
            }
        });
        assert_eq!(count(), 1);
        // a later start of the program
        source_in(&dir, &url).refresh(WAIT);
        assert!(source.refresh_in_background().is_none());
        assert_eq!(count(), 1);

        let age = |seconds: i64| {
            write_json(
                &source.state,
                &State {
                    checked_at: now() - seconds,
                    latest: Some("99.0.0".into()),
                },
            )
            .unwrap();
        };
        age(INTERVAL_S - 60);
        source.refresh(WAIT);
        assert_eq!(count(), 1);
        age(INTERVAL_S);
        source.refresh_in_background().expect("due").join().unwrap();
        assert_eq!(count(), 2);
        // the failed look keeps what an earlier one found
        assert_eq!(newer(&source.state).unwrap().version, "99.0.0");
        // a time ahead of the clock does not stop the looks for good
        age(-10 * INTERVAL_S);
        source.refresh(WAIT);
        assert_eq!(count(), 3);
    }

    #[test]
    fn a_slow_server_is_given_up_and_does_not_hold_the_caller_of_the_background_look() {
        let dir = tempfile::tempdir().unwrap();
        // accepts and never answers
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let source = source_in(&dir, &format!("http://{}/latest", listener.local_addr().unwrap()));
        let started = Instant::now();
        source.refresh(Duration::from_millis(300));
        assert!(started.elapsed() < WAIT);
        assert_eq!(newer(&source.state), None);

        std::fs::remove_file(&source.state).unwrap();
        let started = Instant::now();
        let look = source.refresh_in_background().expect("due");
        assert!(started.elapsed() < Duration::from_secs(5), "the caller goes on");
        drop(look);
    }

    /// The timeout of the client holds for each read of a body, not for the whole of it.
    #[test]
    fn an_answer_sent_in_small_pieces_does_not_hold_the_caller_past_its_wait() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let source = source_in(&dir, &format!("http://{}/latest", listener.local_addr().unwrap()));
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 600\r\n\r\n");
            // a minute in all, each piece well within the timeout of a read
            for _ in 0..600 {
                std::thread::sleep(Duration::from_millis(100));
                if stream.write_all(b" ").is_err() {
                    break;
                }
            }
        });
        let started = Instant::now();
        source.refresh(Duration::from_secs(2));
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "held for {:?}",
            started.elapsed()
        );
        assert_eq!(newer(&source.state), None);
    }

    #[test]
    fn a_state_that_cannot_be_written_means_no_request() {
        let dir = tempfile::tempdir().unwrap();
        let (url, requests) = serve("200 OK", release("v99.0.0", false, false));
        let file = dir.path().join("cfg");
        std::fs::write(&file, "a file, not a directory").unwrap();
        source_in(&dir, &url).refresh(WAIT);
        assert_eq!(requests.lock().unwrap().len(), 0);
    }
}
