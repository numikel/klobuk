//! Worker runs and the merge queue model.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::ids::IssueId;
use crate::model::{str_enum, Comment, CommentType, ParseEnumError, LANE_HUMAN};
use crate::vcs::GateResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Starting,
    Working,
    Blocked,
    Finishing,
    Verifying,
    Succeeded,
    Failed,
    Stalled,
    OverBudget,
    Aborted,
}
str_enum!(RunState, "run state", {
    Starting => "starting", Working => "working", Blocked => "blocked", Finishing => "finishing",
    Verifying => "verifying", Succeeded => "succeeded", Failed => "failed", Stalled => "stalled",
    OverBudget => "over_budget", Aborted => "aborted",
});

impl RunState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, RunState::Succeeded | RunState::Failed | RunState::Aborted)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub issue_id: IssueId,
    pub attempt: i64,
    pub runtime: String,
    pub agent_name: Option<String>,
    pub workspace_id: Option<String>,
    pub pane_id: Option<String>,
    pub claude_session_id: Option<String>,
    pub transcript_path: Option<String>,
    pub worktree: String,
    pub branch: String,
    pub base_sha: String,
    pub state: RunState,
    pub budget_usd: Option<f64>,
    pub cost_usd: f64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub turns: i64,
    pub tool_calls: i64,
    pub exit_reason: Option<String>,
    pub report_path: Option<String>,
    pub started_at: String,
    pub last_seen_at: Option<String>,
    pub finished_at: Option<String>,
    pub herdr_revision: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewRun {
    pub issue_id: IssueId,
    pub runtime: String,
    pub worktree: String,
    pub branch: String,
    pub base_sha: String,
    pub budget_usd: Option<f64>,
}

/// Partial update; `None` leaves the column untouched.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunPatch {
    pub state: Option<RunState>,
    pub agent_name: Option<String>,
    pub workspace_id: Option<String>,
    pub pane_id: Option<String>,
    pub claude_session_id: Option<String>,
    pub transcript_path: Option<String>,
    pub cost_usd: Option<f64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub turns: Option<i64>,
    pub tool_calls: Option<i64>,
    pub exit_reason: Option<String>,
    pub report_path: Option<String>,
    pub last_seen_at: Option<String>,
    pub finished_at: Option<String>,
    pub herdr_revision: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeState {
    Queued,
    Rebasing,
    Gating,
    Reviewing,
    PrOpen,
    Merging,
    Merged,
    Failed,
    Blocked,
    Skipped,
}
str_enum!(MergeState, "merge state", {
    Queued => "queued", Rebasing => "rebasing", Gating => "gating", Reviewing => "reviewing", PrOpen => "pr_open",
    Merging => "merging", Merged => "merged", Failed => "failed", Blocked => "blocked", Skipped => "skipped",
});

impl MergeState {
    pub fn is_terminal(&self) -> bool {
        matches!(self, MergeState::Merged | MergeState::Skipped)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeItem {
    pub id: i64,
    pub issue_id: IssueId,
    pub run_id: Option<String>,
    pub branch: String,
    pub state: MergeState,
    pub attempts: i64,
    pub head_sha: Option<String>,
    pub rebased_onto: Option<String>,
    pub pr_url: Option<String>,
    pub gate_results: Vec<GateResult>,
    pub last_error: Option<String>,
    pub enqueued_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MergePatch {
    pub state: Option<MergeState>,
    pub attempts: Option<i64>,
    pub head_sha: Option<String>,
    pub rebased_onto: Option<String>,
    pub pr_url: Option<String>,
    pub gate_results: Option<Vec<GateResult>>,
    pub last_error: Option<Option<String>>,
}

/// Which gate run a [`Validation`] records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationKind {
    /// The verification of a worker's finish, in its worktree.
    Verify,
    /// The merge queue's gate run, after the rebase.
    Merge,
    /// The gates on the default branch after a merge.
    Main,
}
str_enum!(ValidationKind, "validation kind", {
    Verify => "verify", Merge => "merge", Main => "main",
});

/// One finished validation run, kept for good. Gate reruns are `GateResult::attempts - 1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Validation {
    pub id: i64,
    pub issue_id: IssueId,
    pub run_id: Option<String>,
    pub kind: ValidationKind,
    /// Verification and main: the n-th of its kind for the issue. Merge: the attempt of the queue item.
    pub attempt: i64,
    /// The commit the gates ran on.
    pub head: Option<String>,
    pub started_at: String,
    pub finished_at: String,
    /// The verdict of the run: the gates and, for a verification, the checks in front of them.
    pub ok: bool,
    /// The first line of why it failed.
    pub note: Option<String>,
    pub gates: Vec<GateResult>,
}

/// What a caller knows of a run that just ended; the store adds the id and the end time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewValidation {
    pub issue_id: IssueId,
    pub run_id: Option<String>,
    pub kind: ValidationKind,
    /// `None`: the store counts the issue's validations of this kind.
    pub attempt: Option<i64>,
    pub head: Option<String>,
    pub started_at: String,
    pub ok: bool,
    pub note: Option<String>,
    pub gates: Vec<GateResult>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_state_strings_round_trip() {
        assert_eq!("over_budget".parse::<RunState>().unwrap(), RunState::OverBudget);
        assert_eq!(
            serde_json::to_string(&RunState::OverBudget).unwrap(),
            "\"over_budget\""
        );
        assert!(RunState::Succeeded.is_terminal());
        assert!(RunState::Aborted.is_terminal());
        assert!(!RunState::Blocked.is_terminal());
    }

    #[test]
    fn merge_state_strings_round_trip() {
        assert_eq!(serde_json::to_string(&MergeState::PrOpen).unwrap(), "\"pr_open\"");
        assert!(MergeState::Merged.is_terminal());
        assert!(MergeState::Skipped.is_terminal());
        assert!(!MergeState::Blocked.is_terminal());
    }

    #[test]
    fn patches_default_to_no_change() {
        let p = RunPatch::default();
        assert!(p.state.is_none() && p.cost_usd.is_none() && p.tool_calls.is_none());
        let m = MergePatch::default();
        assert!(m.state.is_none() && m.last_error.is_none());
    }

    #[test]
    fn gate_result_serde() {
        let g = GateResult {
            name: "fmt".into(),
            ok: false,
            exit_code: Some(1),
            duration_ms: 12,
            tail: "x".into(),
            attempts: 1,
            skipped: None,
        };
        let s = serde_json::to_string(&g).unwrap();
        assert!(s.contains("\"name\":\"fmt\"") && s.contains("\"ok\":false"));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionState {
    Pending,
    /// Allowed for one call.
    Allowed,
    /// Allowed, and the answer to later identical requests of the same run.
    AllowedRun,
    Denied,
    /// Nobody answered through klobuk: the hook gave up, or the window of the session did.
    Unanswered,
}
str_enum!(PermissionState, "permission state", {
    Pending => "pending", Allowed => "allowed", AllowedRun => "allowed_run", Denied => "denied",
    Unanswered => "unanswered",
});

/// One tool call a session asked permission for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permission {
    pub id: i64,
    pub issue_id: IssueId,
    pub run_id: String,
    pub tool: String,
    /// The tool's input as JSON text, as the session sent it.
    pub input: String,
    pub state: PermissionState,
    /// The reason of a denial.
    pub reason: Option<String>,
    /// The request whose "for this run" answer allowed this one.
    pub covered_by: Option<i64>,
    pub asked_at: String,
    pub settled_at: Option<String>,
}

/// What the owner says to a pending [`Permission`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionAnswer {
    Once,
    /// This call, and every later one of the run with the same tool and input.
    ForRun,
    /// The sentence the session receives as the reason.
    Deny(String),
}

/// How long after the last sign of its hook a pending request can still be answered.
pub const PERMISSION_STALE_S: i64 = 60;

/// What a grant "for this run" matches besides the tool: the input, for `Bash` without `description`,
/// which the session words anew for every call. Every other difference is a different request.
pub fn permission_key(tool: &str, input: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(input) {
        Ok(serde_json::Value::Object(mut map)) if tool == "Bash" => {
            map.remove("description");
            serde_json::Value::Object(map).to_string()
        }
        _ => input.to_string(),
    }
}

/// `text` with every control character, and every character that reorders, hides or imitates text,
/// written out as `‹U+001B›` and a line break as `⏎` (neither can be mistaken for a typed `\n`): what a
/// session sent is shown, never interpreted by a terminal.
pub fn visible_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push('⏎'),
            ' ' => out.push(' '),
            c if c.is_control() || c.is_whitespace() || is_invisible(c) => {
                out.push_str(&format!("‹U+{:04X}›", c as u32))
            }
            c => out.push(c),
        }
    }
    out
}

/// A document of several lines as a terminal may print it: its line breaks and tabs stay, everything
/// else [`visible_controls`] writes out is written out here too.
pub fn visible_document(text: &str) -> String {
    let line = |l: &str| l.split('\t').map(visible_controls).collect::<Vec<_>>().join("\t");
    text.replace("\r\n", "\n")
        .split('\n')
        .map(line)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Characters a terminal shows as nothing, as a blank or not at all: Unicode's default-ignorable and
/// format characters, private use, non-characters and the blank Braille pattern.
fn is_invisible(c: char) -> bool {
    matches!(u32::from(c),
        0xad | 0x34f | 0x600..=0x605 | 0x61c | 0x6dd | 0x70f | 0x890..=0x891 | 0x8e2
        | 0x115f..=0x1160 | 0x17b4..=0x17b5 | 0x180b..=0x180f | 0x200b..=0x200f | 0x202a..=0x202e
        | 0x2060..=0x206f | 0x2800 | 0x3164 | 0xe000..=0xf8ff | 0xfdd0..=0xfdef | 0xfe00..=0xfe0f
        | 0xfeff | 0xffa0 | 0xfff0..=0xfffb | 0x110bd | 0x110cd | 0x13430..=0x1343f
        | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a | 0xe0000..=0xe0fff | 0xf0000..=0x10ffff
    ) || u32::from(c) & 0xfffe == 0xfffe
}

/// The input of a request as lines fit to show, nothing left out: `field: value` per field, a value of
/// several lines goes on indented (so no value can pass for a field), each line break shown as `⏎`.
pub fn permission_lines(input: &str) -> Vec<String> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str(input) else {
        return vec![visible_controls(input)];
    };
    let mut lines = Vec::new();
    for (key, value) in &map {
        let text = match value {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        for (i, part) in text.split_inclusive('\n').enumerate() {
            let part = visible_controls(part);
            lines.push(if i == 0 {
                format!("{}: {part}", visible_controls(key))
            } else {
                format!("    {part}")
            });
        }
        if text.is_empty() {
            lines.push(format!("{}: ", visible_controls(key)));
        }
    }
    lines
}

/// The request in one line, for a list, a reminder or a status line: the command or the path when the
/// input has one, else the whole input.
pub fn permission_summary(p: &Permission) -> String {
    let value: serde_json::Value = serde_json::from_str(&p.input).unwrap_or_default();
    let what = ["command", "file_path", "url"]
        .iter()
        .find_map(|k| value[*k].as_str())
        .unwrap_or(&p.input);
    format!(
        "#{} {}: {}",
        p.id,
        visible_controls(&p.tool),
        visible_controls(what)
    )
}

/// Event: a session asked for permission; payload `{id, tool, state}`.
pub const PERMISSION_ASKED: &str = "permission.asked";
/// Event: the owner answered a request; payload `{id, state}`.
pub const PERMISSION_ANSWERED: &str = "permission.answered";

/// Event: a run whose worker ended its turn now waits for the owner; payload `{comment_id}`.
pub const OWNER_WAIT: &str = "run.owner_wait";
/// Event: the hook recorded an AskUserQuestion dialog; payload `{tool_use_id, questions:[{id,text}]}`.
pub const DIALOG_ASKED: &str = "dialog.asked";
/// Event: the answer `comment_id` reached the worker's session (a reply, a dialog, typed into the pane).
pub const ANSWER_SENT: &str = "run.answer_sent";
/// Event: a run failed because its session could not be reached any more; payload `{reason}`.
pub const RUN_LOST: &str = "run.lost";
/// Event: a recorded dialog closed without a choice; payload `{ids}`.
pub const DIALOG_CLOSED: &str = "dialog.closed";

/// The newest BLOCKER or QUESTION the worker of `run` addressed to the human in this run that is still
/// open: not answered, and (a BLOCKER) not followed by a comment of the human.
pub fn owner_ask<'a>(run: &Run, comments: &'a [Comment]) -> Option<&'a Comment> {
    let author = format!("agent:{}", run.issue_id);
    let at = |t: &str| OffsetDateTime::parse(t, &Rfc3339).ok();
    let started = at(&run.started_at);
    comments
        .iter()
        .filter(|c| matches!(c.kind, CommentType::Blocker | CommentType::Question))
        .filter(|c| c.author == author && c.to_lane == LANE_HUMAN && c.resolved_at.is_none())
        .filter(|c| at(&c.created_at) >= started)
        .filter(|c| {
            !comments.iter().any(|a| {
                a.reply_to == Some(c.id) && a.kind == CommentType::Answer
                    || c.kind == CommentType::Blocker && a.id > c.id && a.author == LANE_HUMAN
            })
        })
        .max_by_key(|c| c.id)
}

#[cfg(test)]
mod permission_text_tests {
    use super::*;

    #[test]
    fn escape_sequences_and_hidden_characters_are_written_out() {
        assert_eq!(
            visible_controls("a\x1b[31mred\x07\r\u{9b}\u{202e}b\u{200b}ąż"),
            "a‹U+001B›[31mred‹U+0007›‹U+000D›‹U+009B›‹U+202E›b‹U+200B›ąż"
        );
    }

    #[test]
    fn invisible_characters_outside_the_control_class_are_written_out_too() {
        for c in [
            '\u{e0041}',
            '\u{fe0f}',
            '\u{3164}',
            '\u{180e}',
            '\u{a0}',
            '\u{3000}',
            '\u{2800}',
            '\u{e000}',
            '\u{34f}',
            '\u{1d173}',
        ] {
            let shown = visible_controls(&c.to_string());
            assert_eq!(shown, format!("‹U+{:04X}›", c as u32));
        }
        // a typed backslash-n is not a line break
        assert_eq!(visible_controls("a\\nb\nc"), "a\\nb⏎c");
    }

    #[test]
    fn a_value_of_several_lines_cannot_pass_for_a_field() {
        let input = serde_json::json!({
            "command": "echo hi\ncommand: ls\n\x1b]0;title\x07",
            "description": "",
            "timeout": 5,
        })
        .to_string();
        assert_eq!(
            permission_lines(&input),
            [
                "command: echo hi⏎",
                "    command: ls⏎",
                "    ‹U+001B›]0;title‹U+0007›",
                "description: ",
                "timeout: 5",
            ]
        );
    }

    #[test]
    fn only_the_description_of_bash_is_left_out_of_a_grant() {
        let input = r#"{"command":"ls","description":"list","timeout":5}"#;
        let again = r#"{"command":"ls","description":"other words","timeout":5}"#;
        assert_eq!(permission_key("Bash", input), permission_key("Bash", again));
        assert_ne!(permission_key("Write", input), permission_key("Write", again));
        assert_ne!(
            permission_key("Bash", input),
            permission_key("Bash", r#"{"command":"ls"}"#)
        );
        assert_eq!(permission_key("Bash", "not json"), "not json");
    }
}

#[cfg(test)]
mod owner_ask_tests {
    use super::*;

    fn run() -> Run {
        serde_json::from_value(serde_json::json!({
            "id": "r1", "issue_id": "asf-1", "attempt": 1, "runtime": "fake", "state": "working",
            "worktree": "w", "branch": "b", "base_sha": "s", "cost_usd": 0.0, "input_tokens": 0,
            "output_tokens": 0, "turns": 0, "tool_calls": 0, "started_at": "2030-01-01T10:00:00Z"
        }))
        .unwrap()
    }

    fn comment(id: i64, author: &str, kind: CommentType, at: &str) -> Comment {
        serde_json::from_value(serde_json::json!({
            "id": id, "issue_id": "asf-1", "author": author, "type": kind, "to_lane": "human",
            "body": "need ffmpeg", "reply_to": null, "resolved_at": null, "created_at": at
        }))
        .unwrap()
    }

    const AT: &str = "2030-01-01T10:05:00Z";

    fn found(comments: &[Comment]) -> Option<i64> {
        owner_ask(&run(), comments).map(|c| c.id)
    }

    #[test]
    fn the_workers_newest_open_blocker_or_question_is_found() {
        let list = [
            comment(1, "agent:asf-1", CommentType::Blocker, AT),
            comment(2, "agent:asf-1", CommentType::Question, AT),
        ];
        assert_eq!(found(&list), Some(2));
    }

    #[test]
    fn other_authors_older_runs_and_other_kinds_do_not_count() {
        assert_eq!(
            found(&[comment(1, "orchestrator", CommentType::Blocker, AT)]),
            None
        );
        assert_eq!(
            found(&[comment(1, "agent:asf-2", CommentType::Blocker, AT)]),
            None
        );
        assert_eq!(
            found(&[comment(
                1,
                "agent:asf-1",
                CommentType::Blocker,
                "2030-01-01T09:00:00Z"
            )]),
            None
        );
        assert_eq!(found(&[comment(1, "agent:asf-1", CommentType::Status, AT)]), None);
    }

    #[test]
    fn an_answer_or_a_later_human_comment_closes_it() {
        let mut answer = comment(2, "human", CommentType::Answer, AT);
        answer.reply_to = Some(1);
        answer.to_lane = "asf-1".into();
        let asked = comment(1, "agent:asf-1", CommentType::Question, AT);
        assert_eq!(found(&[asked.clone(), answer]), None);
        let blocker = comment(1, "agent:asf-1", CommentType::Blocker, AT);
        let note = comment(2, "human", CommentType::Fyi, AT);
        assert_eq!(found(&[blocker, note.clone()]), None);
        assert_eq!(
            found(&[asked, note]),
            Some(1),
            "a QUESTION needs an ANSWER, not just a remark"
        );
    }
}
