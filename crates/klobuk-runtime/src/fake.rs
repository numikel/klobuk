//! File-backed fake runtime: lets several `klobuk` processes (CLI tests) share one simulated Herdr.
//!
//! State lives in a JSON file. A `script` can pre-seed responses: `start_agent` and `info` are
//! queues consumed in order (`{"error":"not_ready"}`, `{"error":"timeout"}` or
//! `{"state":"idle","session_id":"…"}`); `screen` seeds what `read` returns. Every call is appended
//! to `log`.
//!
//! A scripted `{"error":"timeout"}` start leaves the agent registered in state `unknown`: a re-read
//! sees `unknown` unless an `info` entry (`{"state":"idle"}`) says the agent came up after all, and
//! closing the workspace drops it, so the next `start_agent` on a fresh workspace starts clean.
//!
//! A scripted `prompt` entry `{"error":"stalled"|"timeout"}` types the text but does not submit it;
//! `"swallow_enter": N` makes the input box ignore the first N Enters that follow.
//!
//! A scripted `prompt` entry `{"unsent": true}` is the opposite: the call succeeds and reports the
//! agent as taken (`working`), yet the text never left the input box. `read` then ends on that box
//! (two rules around `❯ <text>`) until an Enter submits it (`swallow_enter` applies here too), or,
//! with `"lag_ms": N`, until the box clears by itself N ms later.
//!
//! Like Herdr, `read` of a working agent is refused (`agent_not_idle`) when it asks for more lines
//! than the pane has rows (`"rows"`, default 40); `read_visible` gives the last `rows` lines and works
//! in every state. A scripted `read_visible` entry `{"error":"…"}` makes that call fail.
//!
//! `"box": "…"` in an `unsent` or error entry is how the pane draws that input box (wrapped lines,
//! borders). Unlike `screen`, it is gone once the text is submitted.
//!
//! Herdr reports a state change late (up to ~90 s observed live), so the fake can lag too: a `prompt`
//! entry with `"lag_ms": N` means the submission inside the prompt call did take effect, but the agent
//! reports `working` only N ms later (nothing is left in the input box, no Enter is needed);
//! `"enter_lag_ms": N` makes the Enter that finally submits take effect that late instead of at once.
//! While such a change is pending, `wait` really waits for it (up to its timeout), like Herdr's
//! `agent wait`; without one it answers at once, as before.
//!
//! A scripted `open_workspace` entry `{"error":"…"}` is a runtime that cannot be reached: no workspace
//! is made.
//!
//! A scripted `workspaces_of` entry `{"error":"…"}` makes that call fail.
//!
//! `restart_computer` turns an agent into the session Herdr reopens after a restart, as
//! `command_lines` then shows.
//!
//! A scripted `start_agent` entry `{"error":"pane_busy"}` is Herdr's `agent_pane_busy` refusal: the
//! shell of a freshly created pane is not ready yet. It registers no agent.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use klobuk_core::ports::LoopHost;
use klobuk_core::*;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::herdr::same_folder;

/// Herdr starts PowerShell with a script of its own that wraps the prompt.
const IDLE_SHELL: [&str; 4] = [
    r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
    "-NoExit",
    "-Command",
    "if ($null -eq $global:__HerdrOriginalPrompt) { $global:__HerdrOriginalPrompt = $function:prompt }",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LogEntry {
    pub op: String,
    pub args: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Agent {
    info: AgentInfo,
    #[serde(default)]
    pending_enter: bool,
    /// Enters that the input box still ignores before one submits the pending text.
    #[serde(default)]
    swallow_enter: u32,
    /// How late (ms) the Enter that submits the pending text shows up as `working`; 0 = at once.
    #[serde(default)]
    enter_lag_ms: u64,
    /// Epoch ms at which a submission that already took effect becomes visible as `working`.
    #[serde(default)]
    working_at_ms: Option<u64>,
    /// The input box as the bottom of the pane draws it, while the text has not left it.
    #[serde(default)]
    input_box: Option<String>,
    /// Text that joins the history when it leaves the box (the error path has echoed it already).
    #[serde(default)]
    unsent_text: Option<String>,
    /// Epoch ms at which that box clears by itself.
    #[serde(default)]
    input_left_at_ms: Option<u64>,
    pane_id: String,
    workspace_id: String,
    screen: String,
    /// The arguments `claude` runs with in the pane.
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Script {
    #[serde(default)]
    open_workspace: VecDeque<Value>,
    #[serde(default)]
    start_agent: VecDeque<Value>,
    #[serde(default)]
    info: VecDeque<Value>,
    #[serde(default)]
    prompt: VecDeque<Value>,
    #[serde(default)]
    screen: String,
    #[serde(default)]
    read_visible: VecDeque<Value>,
    #[serde(default)]
    rows: Option<u32>,
    /// One entry per `close_workspace`; `{"error": …}` makes that call fail and leaves the workspace.
    #[serde(default)]
    close_workspace: VecDeque<Value>,
    /// One entry per `command_lines`; `{"error": …}` makes that call fail, as Herdr's does without a
    /// server although `health` is fine.
    #[serde(default)]
    command_lines: VecDeque<Value>,
    /// One entry per `workspaces_of`; `{"error": …}` makes that call fail.
    #[serde(default)]
    workspaces_of: VecDeque<Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    script: Script,
    next_ws: u32,
    workspaces: BTreeMap<String, String>,
    /// The label and folder each workspace was opened with.
    #[serde(default)]
    opened_as: BTreeMap<String, (String, PathBuf)>,
    /// What a pane without an agent runs in place of its idle shell.
    #[serde(default)]
    foreground: BTreeMap<String, Vec<String>>,
    agents: BTreeMap<String, Agent>,
    log: Vec<LogEntry>,
}

pub struct FakeRuntime {
    path: PathBuf,
}

fn io(e: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::Io(e.to_string())
}

impl FakeRuntime {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        FakeRuntime { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> Result<State, RuntimeError> {
        if !self.path.exists() {
            return Ok(State::default());
        }
        let raw = std::fs::read_to_string(&self.path).map_err(io)?;
        serde_json::from_str(&raw).map_err(io)
    }

    fn save(&self, st: &State) -> Result<(), RuntimeError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        std::fs::write(&self.path, serde_json::to_string_pretty(st).map_err(io)?).map_err(io)
    }

    /// Mutates state under load/save, logging the call first.
    fn with<T>(
        &self,
        op: &str,
        args: Value,
        f: impl FnOnce(&mut State) -> Result<T, RuntimeError>,
    ) -> Result<T, RuntimeError> {
        let mut st = self.load()?;
        st.log.push(LogEntry {
            op: op.to_string(),
            args,
        });
        let out = f(&mut st);
        self.save(&st)?;
        out
    }

    /// What a restart of the computer leaves: Herdr reopens the pane and starts `claude --resume`
    /// with none of the options it was started with, idle at an empty prompt.
    pub fn restart_computer(&self, name: &str, session_id: &str) -> Result<(), RuntimeError> {
        let mut st = self.load()?;
        let a = agent_mut(&mut st, name)?;
        a.args = vec!["--resume".into(), session_id.into()];
        a.info.state = AgentState::Idle;
        a.input_box = None;
        a.screen.push_str("\n  Interrupted\n");
        self.save(&st)
    }

    /// Herdr no longer knows the agent of `name` by that name, although its pane and process are there.
    pub fn forget_name(&self, name: &str) -> Result<(), RuntimeError> {
        let mut st = self.load()?;
        if let Some(a) = st.agents.remove(name) {
            st.agents.insert(format!("unnamed:{name}"), a);
        }
        self.save(&st)
    }

    /// Herdr gave the ids of the pane of `name` out again: it now holds someone else's `claude`, run
    /// with `args`, idle and under no name of ours.
    pub fn hand_over(&self, name: &str, args: &[&str]) -> Result<(), RuntimeError> {
        let mut st = self.load()?;
        let a = agent_mut(&mut st, name)?;
        a.args = args.iter().map(ToString::to_string).collect();
        a.info.state = AgentState::Idle;
        self.save(&st)?;
        self.forget_name(name)
    }

    /// The pane without an agent runs `argv` from now on.
    pub fn run_in(&self, pane_id: &str, argv: &[&str]) -> Result<(), RuntimeError> {
        let mut st = self.load()?;
        let argv = argv.iter().map(ToString::to_string).collect();
        st.foreground.insert(pane_id.to_string(), argv);
        self.save(&st)
    }

    /// Seeds scripted responses (merged over the current script).
    pub fn script(&self, v: Value) -> Result<(), RuntimeError> {
        let mut st = self.load()?;
        let s: Script = serde_json::from_value(v).map_err(io)?;
        if !s.open_workspace.is_empty() {
            st.script.open_workspace = s.open_workspace;
        }
        if !s.start_agent.is_empty() {
            st.script.start_agent = s.start_agent;
        }
        if !s.info.is_empty() {
            st.script.info = s.info;
        }
        if !s.prompt.is_empty() {
            st.script.prompt = s.prompt;
        }
        if !s.screen.is_empty() {
            st.script.screen = s.screen;
        }
        if !s.read_visible.is_empty() {
            st.script.read_visible = s.read_visible;
        }
        if s.rows.is_some() {
            st.script.rows = s.rows;
        }
        if !s.close_workspace.is_empty() {
            st.script.close_workspace = s.close_workspace;
        }
        if !s.command_lines.is_empty() {
            st.script.command_lines = s.command_lines;
        }
        if !s.workspaces_of.is_empty() {
            st.script.workspaces_of = s.workspaces_of;
        }
        self.save(&st)
    }

    /// The workspaces that are open, by id.
    pub fn open_workspaces(&self) -> Vec<String> {
        self.load()
            .map(|s| s.workspaces.into_keys().collect())
            .unwrap_or_default()
    }

    pub fn log(&self) -> Vec<LogEntry> {
        self.load().map(|s| s.log).unwrap_or_default()
    }

    fn apply_scripted(agent: &mut Agent, v: &Value) {
        if let Some(st) = v.get("state").and_then(Value::as_str) {
            agent.info.state = st.parse().unwrap_or(AgentState::Unknown);
        }
        if let Some(sid) = v.get("session_id").and_then(Value::as_str) {
            agent.info.session_id = Some(sid.to_string());
        }
        agent.info.revision += 1;
        agent.info.state_change_seq = Some(agent.info.revision);
    }
}

fn agent_mut<'a>(st: &'a mut State, name: &str) -> Result<&'a mut Agent, RuntimeError> {
    st.agents
        .get_mut(name)
        .ok_or_else(|| RuntimeError::NotFound(format!("agent {name} not found")))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The input box empties and the text moves into the history: the prompt was submitted.
fn submit_input(a: &mut Agent) {
    a.input_box = None;
    a.input_left_at_ms = None;
    if let Some(text) = a.unsent_text.take() {
        a.screen.push_str(&format!("\n> {text}\n"));
    }
}

/// Makes a lagging state change visible once its time has come.
fn settle(a: &mut Agent) {
    if a.input_left_at_ms.is_some_and(|t| now_ms() >= t) {
        submit_input(a);
    }
    if a.working_at_ms.is_some_and(|t| now_ms() >= t) {
        a.working_at_ms = None;
        a.info.state = AgentState::Working;
        a.info.revision += 1;
        a.info.state_change_seq = Some(a.info.revision);
    }
}

/// The rows of the fake pane, as seen on a real one unless the script says otherwise.
fn pane_rows(st: &State) -> u32 {
    st.script.rows.unwrap_or(40)
}

/// Everything the pane of `name` has shown, oldest line first.
fn full_screen(st: &mut State, name: &str) -> Result<String, RuntimeError> {
    // the scripted `screen` acts as the live display, appended to what the agent accumulated
    let live = st.script.screen.clone();
    let a = agent_mut(st, name)?;
    settle(a);
    let mut screen = a.screen.clone();
    if !live.is_empty() && !screen.ends_with(&live) {
        screen.push('\n');
        screen.push_str(&live);
    }
    // the input box is the lowest thing on a pane
    if let Some(drawn) = &a.input_box {
        if !screen.is_empty() {
            screen.push('\n');
        }
        screen.push_str(drawn);
    }
    Ok(screen)
}

fn last_lines(screen: &str, n: u32) -> String {
    let all: Vec<&str> = screen.lines().collect();
    all[all.len().saturating_sub(n as usize)..].join("\n")
}

impl AgentRuntime for FakeRuntime {
    fn health(&self) -> Result<RuntimeInfo, RuntimeError> {
        self.with("health", json!({}), |_| {
            Ok(RuntimeInfo {
                name: "fake".into(),
                version: "0".into(),
                protocol: None,
            })
        })
    }

    fn open_workspace(&self, r: &OpenWorkspace) -> Result<WorkspaceRef, RuntimeError> {
        let args = json!({ "cwd": r.cwd.to_string_lossy(), "label": r.label, "env": r.env });
        self.with("open_workspace", args, |st| {
            if let Some(v) = st.script.open_workspace.pop_front() {
                if let Some(why) = v.get("error").and_then(Value::as_str) {
                    return Err(RuntimeError::Io(format!("{why} (fake)")));
                }
            }
            st.next_ws += 1;
            let ws = format!("f:w{}", st.next_ws);
            let pane = format!("f:p{}", st.next_ws);
            st.workspaces.insert(ws.clone(), pane.clone());
            st.opened_as.insert(ws.clone(), (r.label.clone(), r.cwd.clone()));
            Ok(WorkspaceRef {
                workspace_id: ws,
                pane_id: pane,
            })
        })
    }

    fn start_agent(&self, r: &StartAgent) -> Result<AgentInfo, RuntimeError> {
        let args = json!({ "name": r.name, "pane_id": r.pane_id, "args": r.args });
        self.with("start_agent", args, |st| {
            let workspace_id = st
                .workspaces
                .iter()
                .find(|(_, p)| **p == r.pane_id)
                .map(|(w, _)| w.clone())
                .unwrap_or_default();
            let screen = st.script.screen.clone();
            let scripted = st.script.start_agent.pop_front();
            if scripted
                .as_ref()
                .is_some_and(|v| v.get("error").and_then(Value::as_str) == Some("pane_busy"))
            {
                return Err(RuntimeError::Protocol(format!(
                    "agent target pane {} is not an available shell ({})",
                    r.pane_id,
                    crate::herdr::PANE_BUSY_CODE
                )));
            }
            if st.agents.get(&r.name).is_some_and(|a| a.pane_id != r.pane_id) {
                if let Some(old) = st.agents.remove(&r.name) {
                    st.agents.insert(format!("unnamed:{}", old.pane_id), old);
                }
            }
            let agent = st.agents.entry(r.name.clone()).or_insert_with(|| Agent {
                info: AgentInfo {
                    state: AgentState::Unknown,
                    launch_pending: true,
                    ..AgentInfo::default()
                },
                pending_enter: false,
                swallow_enter: 0,
                enter_lag_ms: 0,
                working_at_ms: None,
                input_box: None,
                unsent_text: None,
                input_left_at_ms: None,
                pane_id: r.pane_id.clone(),
                workspace_id,
                screen,
                args: Vec::new(),
            });
            agent.args = r.args.clone();
            match scripted {
                Some(v) if v.get("error").and_then(Value::as_str) == Some("timeout") => {
                    // Herdr gave up waiting for the agent status, but the agent is actually coming up
                    agent.info.state = AgentState::Unknown;
                    agent.info.launch_pending = false;
                    Err(RuntimeError::Timeout(format!(
                        "timed out waiting for agent status of {} (fake)",
                        r.name
                    )))
                }
                Some(v) if v.get("error").is_some() => {
                    agent.info.state = AgentState::Blocked;
                    agent.info.launch_pending = true;
                    Err(RuntimeError::NotReady(format!(
                        "agent {} is blocked during startup (fake)",
                        r.name
                    )))
                }
                Some(v) => {
                    FakeRuntime::apply_scripted(agent, &v);
                    agent.info.launch_pending = false;
                    agent.info.interactive_ready = true;
                    Ok(agent.info.clone())
                }
                None => {
                    agent.info.state = AgentState::Idle;
                    agent.info.launch_pending = false;
                    agent.info.interactive_ready = true;
                    agent.info.revision += 1;
                    Ok(agent.info.clone())
                }
            }
        })
    }

    fn prompt(
        &self,
        h: &AgentHandle,
        text: &str,
        until: &[AgentState],
        _timeout_ms: u64,
    ) -> Result<AgentInfo, RuntimeError> {
        let args = json!({ "name": h.name, "text": text, "until": until });
        self.with("prompt", args, |st| {
            let scripted = st.script.prompt.pop_front();
            let a = agent_mut(st, &h.name)?;
            let drawn = scripted
                .as_ref()
                .and_then(|v| v["box"].as_str())
                .map(str::to_string);
            if let Some(v) = scripted.as_ref().filter(|v| v["unsent"].as_bool() == Some(true)) {
                let rule = "─".repeat(40);
                a.input_box = Some(drawn.unwrap_or_else(|| format!("{rule}\n❯ {text}\n{rule}")));
                a.unsent_text = Some(text.to_string());
                a.swallow_enter = v["swallow_enter"].as_u64().map_or(0, |n| n as u32);
                a.input_left_at_ms = v["lag_ms"].as_u64().map(|lag| now_ms() + lag);
            } else {
                a.screen.push_str(&format!("\n> {text}\n"));
                a.input_box = drawn;
            }
            if let Some(v) = scripted.as_ref().filter(|v| v.get("error").is_some()) {
                // text landed in the input box but Enter was not accepted; `swallow_enter` makes the
                // box ignore that many further Enters too
                a.pending_enter = true;
                a.swallow_enter = v
                    .get("swallow_enter")
                    .and_then(Value::as_u64)
                    .map_or(0, |n| n as u32);
                a.enter_lag_ms = v.get("enter_lag_ms").and_then(Value::as_u64).unwrap_or(0);
                if let Some(lag) = v.get("lag_ms").and_then(Value::as_u64) {
                    // the submission took effect after all; the runtime just reports it late
                    a.pending_enter = false;
                    a.working_at_ms = Some(now_ms() + lag);
                }
                return Err(if v.get("error").and_then(Value::as_str) == Some("timeout") {
                    RuntimeError::Timeout(format!(
                        "timed out waiting for agent status of {} (fake prompt)",
                        h.name
                    ))
                } else {
                    RuntimeError::Stalled(format!(
                        "agent prompt produced no observed working or blocked state (fake); current status is {}",
                        a.info.state
                    ))
                });
            }
            a.info.state = until.first().copied().unwrap_or(AgentState::Working);
            a.info.revision += 1;
            a.info.state_change_seq = Some(a.info.revision);
            Ok(a.info.clone())
        })
    }

    fn wait(
        &self,
        h: &AgentHandle,
        until: &[AgentState],
        timeout_ms: u64,
    ) -> Result<AgentInfo, RuntimeError> {
        let args = json!({ "name": h.name, "until": until, "timeout_ms": timeout_ms });
        self.with("wait", args, |st| {
            let a = agent_mut(st, &h.name)?;
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            loop {
                settle(a);
                let ok = if until.is_empty() {
                    a.info.state.is_settled()
                } else {
                    until.contains(&a.info.state)
                };
                if ok {
                    return Ok(a.info.clone());
                }
                // only a pending, lagging change is worth waiting for; otherwise answer at once
                let left = deadline.saturating_duration_since(Instant::now());
                if a.working_at_ms.is_none() || left.is_zero() {
                    return Err(RuntimeError::Timeout(format!(
                        "agent {} is {} (fake wait)",
                        h.name, a.info.state
                    )));
                }
                std::thread::sleep(left.min(Duration::from_millis(20)));
            }
        })
    }

    fn info(&self, h: &AgentHandle) -> Result<AgentInfo, RuntimeError> {
        self.with("info", json!({ "name": h.name }), |st| {
            let scripted = st.script.info.pop_front();
            let a = agent_mut(st, &h.name)?;
            if let Some(v) = scripted {
                FakeRuntime::apply_scripted(a, &v);
            }
            settle(a);
            Ok(a.info.clone())
        })
    }

    fn workspaces_of(&self, label: &str, cwd: &Path) -> Result<Vec<WorkspaceRef>, RuntimeError> {
        let args = json!({ "label": label, "cwd": cwd.to_string_lossy() });
        self.with("workspaces_of", args, |st| {
            let scripted = st.script.workspaces_of.pop_front();
            if let Some(why) = scripted.as_ref().and_then(|v| v["error"].as_str()) {
                return Err(RuntimeError::Io(format!("{why} (fake)")));
            }
            Ok(st
                .opened_as
                .iter()
                // as Herdr: one folder can be spelled in two ways (`RUNNER~1` on Windows)
                .filter(|(_, (l, dir))| l == label && (dir == cwd || same_folder(dir, cwd)))
                .filter_map(|(id, _)| {
                    Some(WorkspaceRef {
                        workspace_id: id.clone(),
                        pane_id: st.workspaces.get(id)?.clone(),
                    })
                })
                .collect())
        })
    }

    fn command_lines(&self, h: &AgentHandle) -> Result<Vec<Vec<String>>, RuntimeError> {
        self.with("command_lines", json!({ "pane_id": h.pane_id }), |st| {
            let scripted = st.script.command_lines.pop_front();
            if let Some(why) = scripted.as_ref().and_then(|v| v["error"].as_str()) {
                return Err(RuntimeError::Protocol(format!("{why} (fake)")));
            }
            // by pane, as Herdr's `pane process-info` does: the agent's name may be gone
            let Some(a) = st.agents.values().find(|a| a.pane_id == h.pane_id) else {
                // a pane without an agent holds its shell; a closed one is not there at all
                return if st.workspaces.values().any(|p| *p == h.pane_id) {
                    // the argv Herdr 0.9.5 reports for an idle pane on Windows
                    let shell = || IDLE_SHELL.map(str::to_string).to_vec();
                    Ok(vec![st.foreground.get(&h.pane_id).cloned().unwrap_or_else(shell)])
                } else {
                    Err(RuntimeError::NotFound(format!("pane {} not found", h.pane_id)))
                };
            };
            let mut argv = vec!["claude".to_string()];
            argv.extend(a.args.iter().cloned());
            Ok(vec![argv])
        })
    }

    fn read(&self, h: &AgentHandle, lines: u32) -> Result<String, RuntimeError> {
        self.with("read", json!({ "name": h.name, "lines": lines }), |st| {
            let rows = pane_rows(st);
            let screen = full_screen(st, &h.name)?;
            if lines > rows && agent_mut(st, &h.name)?.info.state == AgentState::Working {
                return Err(RuntimeError::Protocol(format!(
                    "cannot read {lines} lines while {} is working (agent_not_idle)",
                    h.name
                )));
            }
            Ok(last_lines(&screen, lines))
        })
    }

    fn read_visible(&self, h: &AgentHandle) -> Result<String, RuntimeError> {
        self.with("read_visible", json!({ "name": h.name }), |st| {
            if let Some(why) = st
                .script
                .read_visible
                .pop_front()
                .and_then(|v| v["error"].as_str().map(str::to_string))
            {
                return Err(RuntimeError::Protocol(format!("{why} (fake)")));
            }
            let rows = pane_rows(st);
            let screen = full_screen(st, &h.name)?;
            Ok(last_lines(&screen, rows))
        })
    }

    fn send_keys(&self, h: &AgentHandle, keys: &[&str]) -> Result<(), RuntimeError> {
        self.with("send_keys", json!({ "name": h.name, "keys": keys }), |st| {
            // as Herdr's `agent send-keys`: the target is a name, or the pane that hosts the agent
            let name = match st.agents.iter().find(|(_, a)| a.pane_id == h.name) {
                Some((name, _)) => name.clone(),
                None => h.name.clone(),
            };
            let a = agent_mut(st, &name)?;
            if keys.contains(&"enter") && (a.pending_enter || a.input_box.is_some()) {
                if a.swallow_enter > 0 {
                    a.swallow_enter -= 1;
                    return Ok(());
                }
                submit_input(a);
                if a.pending_enter {
                    a.pending_enter = false;
                    if a.enter_lag_ms > 0 {
                        a.working_at_ms = Some(now_ms() + a.enter_lag_ms);
                    } else {
                        a.info.state = AgentState::Working;
                        a.info.revision += 1;
                        a.info.state_change_seq = Some(a.info.revision);
                    }
                }
            }
            Ok(())
        })
    }

    fn focus(&self, h: &AgentHandle) -> Result<(), RuntimeError> {
        self.with("focus", json!({ "name": h.name }), |_| Ok(()))
    }

    fn report(
        &self,
        pane_id: &str,
        title: Option<&str>,
        tokens: &[(String, String)],
    ) -> Result<(), RuntimeError> {
        self.with(
            "report",
            json!({ "pane_id": pane_id, "title": title, "tokens": tokens }),
            |_| Ok(()),
        )
    }

    fn close_workspace(&self, workspace_id: &str) -> Result<(), RuntimeError> {
        self.with("close_workspace", json!({ "workspace_id": workspace_id }), |st| {
            let scripted = st.script.close_workspace.pop_front();
            if let Some(why) = scripted.as_ref().and_then(|v| v["error"].as_str()) {
                return Err(RuntimeError::Io(format!("{why} (fake)")));
            }
            if st.workspaces.remove(workspace_id).is_none() {
                return Err(RuntimeError::NotFound(format!(
                    "workspace {workspace_id} not found"
                )));
            }
            st.agents.retain(|_, a| a.workspace_id != workspace_id);
            Ok(())
        })
    }

    fn notify(&self, title: &str, body: &str, sound: Option<&str>) -> Result<(), RuntimeError> {
        self.with(
            "notify",
            json!({ "title": title, "body": body, "sound": sound }),
            |_| Ok(()),
        )
    }
}

impl LoopHost for FakeRuntime {
    fn run_in_pane(&self, pane_id: &str, program: &str, args: &[&str]) -> Result<(), RuntimeError> {
        let logged = json!({ "pane_id": pane_id, "program": program, "args": args });
        self.with("run_in_pane", logged, |_| Ok(()))
    }

    fn focus_workspace(&self, workspace_id: &str) -> Result<(), RuntimeError> {
        self.with("focus_workspace", json!({ "workspace_id": workspace_id }), |st| {
            if st.workspaces.contains_key(workspace_id) {
                Ok(())
            } else {
                Err(RuntimeError::NotFound(format!(
                    "workspace {workspace_id} not found"
                )))
            }
        })
    }
}
