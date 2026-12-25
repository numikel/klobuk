//! Domain model shared by the store, scheduler and CLI.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::ids::IssueId;

/// Lane name of the orchestrator session (sees every comment).
pub const LANE_ORCHESTRATOR: &str = "orchestrator";
/// Pseudo-lane for the human operator.
pub const LANE_HUMAN: &str = "human";
/// Broadcast address for comments.
pub const LANE_ALL: &str = "all";

/// Current UTC time as an RFC 3339 string (`2026-11-02T10:00:00Z`).
pub fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .expect("zero nanoseconds is valid")
        .format(&Rfc3339)
        .expect("RFC 3339 formatting cannot fail for UTC")
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("unknown {kind} `{value}`")]
pub struct ParseEnumError {
    pub kind: &'static str,
    pub value: String,
}

/// Defines `FromStr`/`Display` for a fieldless enum using the given string forms.
macro_rules! str_enum {
    ($name:ident, $kind:literal, { $($variant:ident => $s:literal),+ $(,)? }) => {
        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(&self) -> &'static str {
                match self { $($name::$variant => $s),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = ParseEnumError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($s => Ok($name::$variant),)+
                    _ => Err(ParseEnumError { kind: $kind, value: s.to_string() }),
                }
            }
        }
    };
}

pub(crate) use str_enum;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueType {
    Task,
    Review,
    Epic,
}
str_enum!(IssueType, "issue type", { Task => "task", Review => "review", Epic => "epic" });

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Backlog,
    Ready,
    InProgress,
    Blocked,
    InReview,
    Validating,
    Done,
    Cancelled,
}
str_enum!(Status, "status", {
    Backlog => "backlog", Ready => "ready", InProgress => "in-progress", Blocked => "blocked",
    InReview => "in-review", Validating => "validating", Done => "done", Cancelled => "cancelled",
});

impl Status {
    /// Terminal statuses cannot transition anywhere else.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Status::Done | Status::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum CommentType {
    Question,
    Answer,
    Decision,
    Handoff,
    Blocker,
    Status,
    Fyi,
}
str_enum!(CommentType, "comment type", {
    Question => "QUESTION", Answer => "ANSWER", Decision => "DECISION", Handoff => "HANDOFF",
    Blocker => "BLOCKER", Status => "STATUS", Fyi => "FYI",
});

/// How a reviewer settled one acceptance criterion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckKind {
    Read,
    Ran,
    NotRun,
    Failing,
}

/// The reviewer's result for one criterion: `detail` is the command(s) it ran, or why it ran none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub kind: CheckKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Check {
    /// The check in words, as `issue show`, the TUI and the checklist file print it.
    pub fn how(&self) -> String {
        let detail = self.detail.as_deref();
        match (self.kind, detail) {
            (CheckKind::Read, _) => "read in the diff".into(),
            (CheckKind::Ran, d) => format!("ran: {}", d.unwrap_or("-")),
            (CheckKind::NotRun, d) => format!("not run: {}", d.unwrap_or("no reason given")),
            (CheckKind::Failing, Some(d)) => format!("failing; ran: {d}"),
            (CheckKind::Failing, None) => "failing".into(),
        }
    }
}

/// A [`Check`] as it is kept with the issue: the review round it comes from, when the verdict was
/// posted and the reviewer's run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tick {
    #[serde(flatten)]
    pub check: Check,
    pub round: u32,
    pub at: String,
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Acceptance {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<String>,
    /// What the latest reviewer settled for this criterion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick: Option<Tick>,
}

impl Acceptance {
    /// `[x]` confirmed, `[!]` failing, `[-]` not run, `[ ]` unsettled.
    pub fn mark(&self) -> &'static str {
        match self.tick.as_ref().map(|t| t.check.kind) {
            Some(CheckKind::Read | CheckKind::Ran) => "[x]",
            Some(CheckKind::Failing) => "[!]",
            Some(CheckKind::NotRun) => "[-]",
            None => "[ ]",
        }
    }
}

/// `review round 2, 2026-12-22 14:05 UTC`: which review the ticks of `criteria` come from.
pub fn review_label(criteria: &[Acceptance]) -> Option<String> {
    let t = criteria
        .iter()
        .filter_map(|a| a.tick.as_ref())
        .max_by_key(|t| t.round)?;
    let at = t.at.get(..16).unwrap_or(&t.at).replace('T', " ");
    Some(format!("review round {}, {at} UTC", t.round))
}

/// Gives each criterion of `new` that has no tick the one of the criterion of `old` with the same text,
/// so editing the list keeps what was settled for the criteria that did not change.
pub fn carry_ticks(new: &mut [Acceptance], old: &[Acceptance]) {
    for a in new.iter_mut().filter(|a| a.tick.is_none()) {
        a.tick = old.iter().find(|o| o.text == a.text).and_then(|o| o.tick.clone());
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Issue {
    pub id: IssueId,
    pub uid: String,
    pub title: String,
    pub body: String,
    #[serde(rename = "type")]
    pub kind: IssueType,
    pub status: Status,
    pub priority: i64,
    pub parent_id: Option<IssueId>,
    pub file_scope: Vec<String>,
    pub acceptance: Vec<Acceptance>,
    pub estimate: Option<String>,
    pub labels: Vec<String>,
    pub source: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub closed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewIssue {
    pub title: String,
    pub body: String,
    pub kind: IssueType,
    pub status: Status,
    pub priority: i64,
    pub parent_id: Option<IssueId>,
    pub file_scope: Vec<String>,
    pub acceptance: Vec<Acceptance>,
    pub estimate: Option<String>,
    pub labels: Vec<String>,
    pub source: Option<String>,
    pub deps: Vec<IssueId>,
}

impl Default for NewIssue {
    fn default() -> Self {
        NewIssue {
            title: String::new(),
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
        }
    }
}

/// Partial update; `None` leaves a field untouched. Double options clear a nullable field with `Some(None)`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IssuePatch {
    pub title: Option<String>,
    pub body: Option<String>,
    pub priority: Option<i64>,
    pub file_scope: Option<Vec<String>>,
    pub acceptance: Option<Vec<Acceptance>>,
    pub estimate: Option<Option<String>>,
    pub labels: Option<Vec<String>>,
    pub parent_id: Option<Option<IssueId>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Dep {
    pub issue_id: IssueId,
    pub depends_on: IssueId,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Claim {
    pub issue_id: IssueId,
    pub worker: String,
    pub run_id: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub claimed_at: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NewClaim {
    pub worker: String,
    pub run_id: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Comment {
    pub id: i64,
    pub issue_id: IssueId,
    pub author: String,
    #[serde(rename = "type")]
    pub kind: CommentType,
    pub to_lane: String,
    pub body: String,
    pub reply_to: Option<i64>,
    pub resolved_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewComment {
    pub issue_id: IssueId,
    pub author: String,
    pub kind: CommentType,
    pub to_lane: String,
    pub body: String,
    pub reply_to: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub ts: String,
    pub kind: String,
    pub issue_id: Option<IssueId>,
    pub run_id: Option<String>,
    pub actor: Option<String>,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewEvent {
    pub kind: String,
    pub issue_id: Option<IssueId>,
    pub run_id: Option<String>,
    pub actor: Option<String>,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoInfo {
    pub id: String,
    pub root: String,
    pub id_prefix: String,
    pub next_seq: i64,
    pub default_branch: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IssueFilter {
    pub status: Option<Status>,
    pub kind: Option<IssueType>,
    pub label: Option<String>,
    pub parent: Option<IssueId>,
}

/// The events of `klobuk plan new`. They never carry the idea, the task list or an error text the
/// planner wrote: everything in them is a number, an id, a name from the methodology or a fixed
/// sentence.
pub const PLAN_STARTED: &str = "plan.started";
pub const PLAN_STEP_STARTED: &str = "plan.step_started";
pub const PLAN_STEP_ENDED: &str = "plan.step_ended";
pub const PLAN_FINISHED: &str = "plan.finished";
pub const PLAN_FAILED: &str = "plan.failed";

/// One event of one planning run, `plan` being its id.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanEvent {
    Started {
        steps: Vec<String>,
    },
    StepStarted {
        name: String,
        number: usize,
        of: usize,
    },
    StepEnded {
        name: String,
        number: usize,
        of: usize,
        ok: bool,
        seconds: u64,
        /// `None` when a failed step did not say what it cost.
        cost_usd: Option<f64>,
    },
    Finished {
        /// The epic of the plan; `None` with `--no-epic` and `--dry-run`.
        epic: Option<IssueId>,
        created: usize,
        skipped: usize,
        seconds: u64,
        cost_usd: f64,
    },
    Failed {
        code: String,
        reason: String,
        command: String,
    },
}

impl PlanEvent {
    /// The store event. It belongs to the epic of a finished plan, which is how the epic names it.
    pub fn to_new_event(&self, plan: &str, dry_run: bool) -> NewEvent {
        let mut payload = serde_json::json!({ "plan": plan, "dry_run": dry_run });
        let mut issue_id = None;
        let fields = match self {
            PlanEvent::Started { steps } => {
                serde_json::json!({ "steps": steps.len(), "names": steps })
            }
            PlanEvent::StepStarted { name, number, of } => {
                serde_json::json!({ "step": name, "number": number, "of": of })
            }
            PlanEvent::StepEnded {
                name,
                number,
                of,
                ok,
                seconds,
                cost_usd,
            } => serde_json::json!({
                "step": name, "number": number, "of": of, "ok": ok,
                "seconds": seconds, "cost_usd": cost_usd,
            }),
            PlanEvent::Finished {
                epic,
                created,
                skipped,
                seconds,
                cost_usd,
            } => {
                issue_id = epic.clone();
                serde_json::json!({
                    "epic": epic, "created": created, "skipped": skipped,
                    "seconds": seconds, "cost_usd": cost_usd,
                })
            }
            PlanEvent::Failed {
                code,
                reason,
                command,
            } => {
                serde_json::json!({ "code": code, "reason": reason, "command": command })
            }
        };
        if let (Some(all), serde_json::Value::Object(more)) = (payload.as_object_mut(), fields) {
            all.extend(more);
        }
        NewEvent {
            kind: match self {
                PlanEvent::Started { .. } => PLAN_STARTED,
                PlanEvent::StepStarted { .. } => PLAN_STEP_STARTED,
                PlanEvent::StepEnded { .. } => PLAN_STEP_ENDED,
                PlanEvent::Finished { .. } => PLAN_FINISHED,
                PlanEvent::Failed { .. } => PLAN_FAILED,
            }
            .into(),
            issue_id,
            run_id: None,
            actor: None,
            payload,
        }
    }
}

/// Where one step of a planning run has got to.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanStepState {
    Waiting,
    /// Since the RFC 3339 time it started.
    Running(String),
    Done {
        seconds: u64,
        cost_usd: Option<f64>,
    },
    Failed {
        seconds: u64,
        cost_usd: Option<f64>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlanStep {
    pub name: String,
    pub state: PlanStepState,
}

/// How a planning run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanEnd {
    Finished { epic: Option<IssueId> },
    Failed { reason: String, command: String },
}

/// One planning run: an entry of its own, neither an issue nor an epic, read back from its events.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanRun {
    pub id: String,
    pub dry_run: bool,
    pub started_at: String,
    /// When it last stored an event: for a failed run, when it failed.
    pub last_at: String,
    pub steps: Vec<PlanStep>,
    /// `None` while it runs, and for a run that was cut off.
    pub end: Option<(String, PlanEnd)>,
}

/// The planning runs of `events`, which are oldest first, in the order they started.
pub fn plan_runs<'a>(events: impl IntoIterator<Item = &'a Event>) -> Vec<PlanRun> {
    let mut runs: Vec<PlanRun> = Vec::new();
    for e in events {
        if !e.kind.starts_with("plan.") {
            continue;
        }
        let p = &e.payload;
        let Some(id) = p["plan"].as_str() else {
            continue;
        };
        if e.kind == PLAN_STARTED {
            let names = p["names"].as_array().into_iter().flatten();
            runs.push(PlanRun {
                id: id.to_string(),
                dry_run: p["dry_run"] == true,
                started_at: e.ts.clone(),
                last_at: e.ts.clone(),
                steps: names
                    .filter_map(|n| n.as_str())
                    .map(|n| PlanStep {
                        name: n.to_string(),
                        state: PlanStepState::Waiting,
                    })
                    .collect(),
                end: None,
            });
            continue;
        }
        let Some(run) = runs.iter_mut().find(|r| r.id == id) else {
            continue;
        };
        run.last_at.clone_from(&e.ts);
        let text = |key: &str| p[key].as_str().unwrap_or_default().to_string();
        let step = p["number"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok()?.checked_sub(1));
        let state = match e.kind.as_str() {
            PLAN_STEP_STARTED => Some(PlanStepState::Running(e.ts.clone())),
            PLAN_STEP_ENDED => {
                let seconds = p["seconds"].as_u64().unwrap_or_default();
                let cost_usd = p["cost_usd"].as_f64();
                Some(if p["ok"] == true {
                    PlanStepState::Done { seconds, cost_usd }
                } else {
                    PlanStepState::Failed { seconds, cost_usd }
                })
            }
            PLAN_FINISHED => {
                let epic = p["epic"].as_str().and_then(|s| s.parse().ok());
                run.end = Some((e.ts.clone(), PlanEnd::Finished { epic }));
                None
            }
            PLAN_FAILED => {
                let (reason, command) = (text("reason"), text("command"));
                run.end = Some((e.ts.clone(), PlanEnd::Failed { reason, command }));
                None
            }
            _ => None,
        };
        if let (Some(state), Some(step)) = (state, step.and_then(|n| run.steps.get_mut(n))) {
            step.state = state;
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_serde_kebab() {
        assert_eq!(
            serde_json::to_string(&Status::InProgress).unwrap(),
            "\"in-progress\""
        );
        let s: Status = serde_json::from_str("\"in-review\"").unwrap();
        assert_eq!(s, Status::InReview);
        assert_eq!("blocked".parse::<Status>().unwrap(), Status::Blocked);
        assert_eq!(Status::Done.to_string(), "done");
        assert!(Status::Done.is_terminal());
        assert!(Status::Cancelled.is_terminal());
        assert!(!Status::Ready.is_terminal());
    }

    #[test]
    fn validating_sits_between_in_review_and_done() {
        assert_eq!(Status::Validating.to_string(), "validating");
        assert_eq!("validating".parse::<Status>().unwrap(), Status::Validating);
        assert_eq!(
            serde_json::to_string(&Status::Validating).unwrap(),
            "\"validating\""
        );
        assert!(!Status::Validating.is_terminal());
        let pos = |s: Status| Status::ALL.iter().position(|x| *x == s).unwrap();
        assert_eq!(pos(Status::Validating), pos(Status::InReview) + 1);
        assert_eq!(pos(Status::Done), pos(Status::Validating) + 1);
    }

    #[test]
    fn issue_type_serde_lower() {
        assert_eq!(serde_json::to_string(&IssueType::Review).unwrap(), "\"review\"");
        assert_eq!("epic".parse::<IssueType>().unwrap(), IssueType::Epic);
        assert!("Epic".parse::<IssueType>().is_err());
    }

    #[test]
    fn comment_type_serde_upper() {
        assert_eq!(serde_json::to_string(&CommentType::Fyi).unwrap(), "\"FYI\"");
        assert_eq!("HANDOFF".parse::<CommentType>().unwrap(), CommentType::Handoff);
        assert_eq!(CommentType::Question.to_string(), "QUESTION");
    }

    #[test]
    fn new_issue_default_is_backlog_priority_2() {
        let n = NewIssue::default();
        assert_eq!(n.status, Status::Backlog);
        assert_eq!(n.priority, 2);
        assert_eq!(n.kind, IssueType::Task);
        assert!(n.deps.is_empty());
    }

    #[test]
    fn now_is_rfc3339_utc() {
        let s = now_rfc3339();
        assert!(s.ends_with('Z'), "{s}");
        assert!(s.len() >= 20);
    }

    fn stored(seq: u64, e: NewEvent) -> Event {
        Event {
            seq,
            ts: format!("2026-01-15T14:00:{seq:02}Z"),
            kind: e.kind,
            issue_id: e.issue_id,
            run_id: e.run_id,
            actor: e.actor,
            payload: e.payload,
        }
    }

    #[test]
    fn two_planning_runs_are_read_back_apart_with_their_steps() {
        let started = |steps: &[&str]| PlanEvent::Started {
            steps: steps.iter().map(|s| (*s).to_string()).collect(),
        };
        let step = |number, ok| PlanEvent::StepEnded {
            name: "a".into(),
            number,
            of: 3,
            ok,
            seconds: 7,
            cost_usd: Some(0.5),
        };
        let second = PlanEvent::StepStarted {
            name: "b".into(),
            number: 2,
            of: 3,
        };
        let events = [
            stored(1, started(&["a", "b", "c"]).to_new_event("one", false)),
            stored(2, started(&["x"]).to_new_event("two", true)),
            stored(3, step(1, true).to_new_event("one", false)),
            stored(4, second.to_new_event("one", false)),
            stored(
                5,
                PlanEvent::Failed {
                    code: "backend".into(),
                    reason: "it broke".into(),
                    command: "klobuk doctor".into(),
                }
                .to_new_event("two", true),
            ),
        ];
        let runs = plan_runs(&events);
        assert_eq!(runs.len(), 2);
        assert_eq!((runs[0].id.as_str(), runs[0].dry_run), ("one", false));
        assert_eq!(
            runs[0].steps.iter().map(|s| s.state.clone()).collect::<Vec<_>>(),
            [
                PlanStepState::Done {
                    seconds: 7,
                    cost_usd: Some(0.5)
                },
                PlanStepState::Running("2026-01-15T14:00:04Z".into()),
                PlanStepState::Waiting,
            ]
        );
        assert_eq!(runs[0].end, None);
        assert!(runs[1].dry_run);
        assert!(matches!(&runs[1].end, Some((_, PlanEnd::Failed { reason, .. })) if reason == "it broke"));
    }

    #[test]
    fn the_finished_event_belongs_to_the_epic_of_the_plan() {
        let epic: IssueId = "asf-7".parse().unwrap();
        let e = PlanEvent::Finished {
            epic: Some(epic.clone()),
            created: 2,
            skipped: 0,
            seconds: 9,
            cost_usd: 1.0,
        }
        .to_new_event("one", false);
        assert_eq!(e.kind, PLAN_FINISHED);
        assert_eq!(e.issue_id, Some(epic));
        assert_eq!(e.payload["epic"], "asf-7");
        assert_eq!(e.payload["plan"], "one");
    }
}
