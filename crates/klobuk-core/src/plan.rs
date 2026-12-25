//! Plan import: markdown task lists → draft issues.
//!
//! Understands the shape produced by common "write a plan" skills (superpowers `writing-plans` and
//! similar): `### Task N: Title`, a `**Files:**` block (`- Create/Modify/Test: path`), checkbox
//! lines as acceptance, `[parallel]` to drop the implicit dependency on the previous task and
//! `**Depends on:** Task 1, Task 2` for explicit ones.

use crate::scheduler::scopes_conflict;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PlanParseError {
    #[error("no tasks found (expected headings like `### Task 1: Title`)")]
    NoTasks,
    #[error("task number {0} appears twice")]
    DuplicateTask(u32),
    #[error("task {task} depends on unknown task {on}")]
    UnknownDependency { task: u32, on: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftTask {
    pub number: u32,
    pub title: String,
    pub body: String,
    pub file_scope: Vec<String>,
    /// The entries of `file_scope` that the task creates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub new_files: Vec<String>,
    pub acceptance: Vec<String>,
    /// Task numbers this task depends on (explicit, or the implicit previous task).
    pub depends_on: Vec<u32>,
    pub parallel: bool,
    pub estimate: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedPlan {
    pub title: String,
    pub goal: Option<String>,
    pub tasks: Vec<DraftTask>,
    /// Checkbox lines the parser attached to no task, in document order.
    #[serde(default)]
    pub ignored: Vec<IgnoredCheckboxes>,
}

/// Checkbox lines under a heading that follows the end of a task and belongs to none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoredCheckboxes {
    /// The nearest heading above them, as written (`## Rollout`).
    pub heading: String,
    pub count: usize,
}

fn strip_bold(s: &str) -> &str {
    s.trim().trim_start_matches("**").trim_end_matches("**").trim()
}

/// `### Task 12: Title [parallel]` → (12, "Title", parallel)
fn task_heading(line: &str) -> Option<(u32, String, bool)> {
    let t = line.trim_start();
    if !t.starts_with('#') {
        return None;
    }
    let rest = t.trim_start_matches('#').trim();
    let lower = rest.to_ascii_lowercase();
    let after = lower.strip_prefix("task")?;
    let rest = &rest[rest.len() - after.len()..];
    let rest = rest.trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    let number: u32 = digits.parse().ok()?;
    let mut title = rest[digits.len()..]
        .trim_start_matches([':', '.', '-', ' ', '\t'])
        .trim()
        .to_string();
    let mut parallel = false;
    for tag in ["[parallel]", "[P]", "[p]"] {
        if title.to_ascii_lowercase().ends_with(&tag.to_ascii_lowercase()) {
            title = title[..title.len() - tag.len()].trim().to_string();
            parallel = true;
        }
    }
    Some((number, title, parallel))
}

/// `**path**` → `path`. A leading `**/` is a glob segment, not a bold marker (`**/target/**`).
fn strip_bold_pair(p: &str) -> &str {
    match p.strip_prefix("**").and_then(|s| s.strip_suffix("**")) {
        Some(inner) if !inner.starts_with('/') => inner,
        _ => p,
    }
}

fn clean_path(raw: &str) -> Option<String> {
    fn unquoted(s: &str) -> &str {
        s.trim().trim_matches('`').trim()
    }
    let p = unquoted(strip_bold_pair(unquoted(raw)));
    // empty, or nothing but stars
    if p.chars().all(|c| c == '*') {
        return None;
    }
    // drop a trailing `:12-34` line range (but not a Windows drive like `C:/`)
    let p = match p.rfind(':') {
        Some(i)
            if i > 1
                && p[i + 1..].chars().all(|c| c.is_ascii_digit() || c == '-')
                && !p[i + 1..].is_empty() =>
        {
            &p[..i]
        }
        _ => p,
    };
    Some(p.replace('\\', "/"))
}

/// Paths from a files line: `- Create: a.rs`, `- Files: a, b`, `Files: a`.
fn paths_in(s: &str) -> Vec<String> {
    let Some((label, after)) = s.split_once(':') else {
        return Vec::new();
    };
    let mut after = after.trim();
    // a bold label (`**Files:** a`) closes right after the colon, or after the last path;
    // a `**` followed by `/` is a glob (`**Files: **/*.rs**`), not the closing marker
    if label.matches("**").count() % 2 == 1 {
        after = after
            .strip_prefix("**")
            .filter(|rest| !rest.starts_with('/'))
            .or_else(|| after.strip_suffix("**"))
            .unwrap_or(after);
    }
    after.split(',').filter_map(clean_path).collect()
}

/// The colon of `tests/a.rs:12` starts a line range; any other colon ends a label.
fn after_label(s: &str) -> Option<(&str, &str)> {
    s.split_once(':')
        .filter(|(_, rest)| !rest.starts_with(|c: char| c.is_ascii_digit()))
}

const LABEL_KEYWORDS: [&str; 6] = ["create", "modify", "test", "delete", "edit", "add"];

/// `Create: a.rs` or `**Test**: a.rs` in a Files block; `tests/**` is a path, not a label.
fn is_labelled_item(item: &str) -> bool {
    after_label(item).is_some_and(|(label, _)| {
        let label = label.trim_start_matches('*').to_ascii_lowercase();
        LABEL_KEYWORDS.iter().any(|k| label.starts_with(k))
    })
}

/// A keyword and a space without a colon (``Create `a.rs` ``, `**Modify** a.rs`): the paths after
/// it, none when prose follows. `None` when the item does not start with a keyword.
fn paths_after_keyword(item: &str) -> Option<Vec<String>> {
    let body = item.trim_start_matches('*');
    let opened = body.len() < item.len();
    let (word, rest) = body.split_once(char::is_whitespace)?;
    let bare = word.trim_end_matches('*');
    if !LABEL_KEYWORDS.contains(&bare.to_ascii_lowercase().as_str()) {
        return None;
    }
    let mut rest = rest.trim();
    // `**Test a.rs**`: the closing marker belongs to the bold label, not to the path
    if opened && bare.len() == word.len() {
        rest = rest.strip_suffix("**").unwrap_or(rest);
    }
    Some(
        rest.split(',')
            .map(str::trim)
            .filter(|p| !p.contains(char::is_whitespace))
            .filter_map(clean_path)
            .collect(),
    )
}

/// The paths of one list item in a Files block.
fn item_paths(item: &str) -> Vec<String> {
    if is_labelled_item(item) {
        paths_in(item)
    } else if let Some(paths) = paths_after_keyword(item) {
        paths
    } else {
        clean_path(item).into_iter().collect()
    }
}

/// Whether the label of a Files item says that its paths do not exist yet.
fn names_new_files(item: &str) -> bool {
    let body = item.trim_start_matches('*').to_ascii_lowercase();
    (body.starts_with("create") || body.starts_with("add"))
        && (is_labelled_item(item) || paths_after_keyword(item).is_some())
}

/// `**Files:**`, or a bare `**Files**` / `Files to touch` heading; `files/list.txt` and
/// `files.toml` are paths: a heading has a colon, a space or the end of the line after "files".
fn is_files_line(bare: &str) -> bool {
    // the stars are the closing marker of a bold `**Files**: a.rs`
    bare.strip_prefix("files")
        .map(|rest| rest.trim_start_matches('*'))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with([':', ' ', '\t']))
}

fn numbers_in(s: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_digit() {
            cur.push(c);
        } else if !cur.is_empty() {
            if let Ok(n) = cur.parse() {
                out.push(n);
            }
            cur.clear();
        }
    }
    out
}

/// Label for checkboxes that have no heading above them.
const NO_HEADING: &str = "(no heading)";

/// Opens a section in `ignored`: the checkboxes that follow are counted under `heading`.
fn open_section(ignored: &mut Vec<IgnoredCheckboxes>, heading: &str) {
    ignored.push(IgnoredCheckboxes {
        heading: heading.trim().to_string(),
        count: 0,
    });
}

/// Counts `line` under the last section of `ignored` when it is a checkbox.
fn count_ignored(ignored: &mut Vec<IgnoredCheckboxes>, line: &str) {
    if !is_checkbox(line.trim()) {
        return;
    }
    if ignored.is_empty() {
        open_section(ignored, NO_HEADING);
    }
    if let Some(section) = ignored.last_mut() {
        section.count += 1;
    }
}

fn is_checkbox(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("- [ ]") || lower.starts_with("- [x]")
}

fn acceptance_text(line: &str) -> String {
    let t = line
        .trim()
        .trim_start_matches("- [ ]")
        .trim_start_matches("- [x]")
        .trim_start_matches("- [X]")
        .trim();
    let t = strip_bold(t);
    // "Step 3: do X" → "do X"
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("step ") {
        if let Some(i) = t.find(':') {
            return t[i + 1..].trim().to_string();
        }
    }
    t.to_string()
}

/// `## Title` → 2: at most 3 spaces of indent, 1 to 6 `#`, then a space or the end of the line.
fn heading_level(line: &str) -> Option<usize> {
    let t = line.trim_start_matches(' ');
    if line.len() - t.len() > 3 {
        return None;
    }
    let rest = t.trim_start_matches('#');
    let level = t.len() - rest.len();
    let ends = rest.is_empty() || rest.starts_with([' ', '\t']);
    ((1..=6).contains(&level) && ends).then_some(level)
}

/// A line that can open or close a fenced code block: the character, the run length, the rest.
fn fence(line: &str) -> Option<(char, usize, &str)> {
    let t = line.trim_start();
    let c = t.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let rest = t.trim_start_matches(c);
    let len = t.len() - rest.len();
    // ```` ```a``` ```` on one line is inline code, not a fence
    (len >= 3 && !(c == '`' && rest.contains('`'))).then_some((c, len, rest))
}

/// Opens or closes the fenced code block that `open` tracks, when `line` is its fence.
fn toggle_fence(open: &mut Option<(char, usize)>, line: &str) {
    match (*open, fence(line)) {
        (None, Some((c, len, _))) => *open = Some((c, len)),
        (Some((c, len)), Some((d, n, rest))) if c == d && n >= len && rest.trim().is_empty() => *open = None,
        _ => {}
    }
}

pub fn parse_md_tasks(md: &str) -> Result<ParsedPlan, PlanParseError> {
    let mut title: Option<String> = None;
    let mut goal: Option<String> = None;
    let mut tasks: Vec<DraftTask> = Vec::new();
    let mut explicit: Vec<Option<Vec<u32>>> = Vec::new();
    let mut files_mode = false;
    // heading level of the current task; 0 before the first one
    let mut task_level = 0;
    // a section heading ended the current task and no task heading followed yet
    let mut outside = false;
    let mut ignored: Vec<IgnoredCheckboxes> = Vec::new();
    let mut open_fence: Option<(char, usize)> = None;

    for raw in md.lines() {
        let line = raw.trim_end();
        if let Some((number, t, parallel)) = task_heading(line) {
            tasks.push(DraftTask {
                number,
                title: t,
                body: String::new(),
                file_scope: Vec::new(),
                new_files: Vec::new(),
                acceptance: Vec::new(),
                depends_on: Vec::new(),
                parallel,
                estimate: None,
            });
            explicit.push(None);
            files_mode = false;
            let t = line.trim_start();
            task_level = t.len() - t.trim_start_matches('#').len();
            outside = false;
            open_fence = None;
            continue;
        }
        toggle_fence(&mut open_fence, line);
        // code comments (`# ...`) inside a fence are not headings
        if open_fence.is_none() && heading_level(line).is_some_and(|level| outside || level <= task_level) {
            outside = true;
            open_section(&mut ignored, line);
        }
        if outside {
            count_ignored(&mut ignored, line);
            continue;
        }
        let Some(task) = tasks.last_mut() else {
            // preamble: no task yet, so its checkboxes belong to none either
            if open_fence.is_none() && heading_level(line).is_some() {
                open_section(&mut ignored, line);
            }
            count_ignored(&mut ignored, line);
            if title.is_none() {
                if let Some(h) = line.trim_start().strip_prefix("# ") {
                    title = Some(h.trim().to_string());
                    continue;
                }
            }
            let lower = line.trim().to_ascii_lowercase();
            if lower.starts_with("**goal:**") || lower.starts_with("goal:") {
                let i = line.find(':').unwrap_or(0);
                goal = Some(
                    line[i + 1..]
                        .trim()
                        .trim_start_matches("**")
                        .trim_end_matches("**")
                        .trim()
                        .to_string(),
                );
            }
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            files_mode = false;
            task.body.push('\n');
            continue;
        }
        if is_checkbox(trimmed) {
            files_mode = false;
            task.acceptance.push(acceptance_text(trimmed));
            continue;
        }
        let bare = strip_bold(trimmed.trim_start_matches("- ")).to_ascii_lowercase();
        if bare.starts_with("depends on") {
            let idx = explicit.len() - 1;
            explicit[idx] = Some(numbers_in(trimmed));
            continue;
        }
        if is_files_line(&bare) {
            let inline = paths_in(trimmed);
            if inline.is_empty() {
                files_mode = true;
            } else {
                task.file_scope.extend(inline);
            }
            continue;
        }
        if files_mode && trimmed.starts_with("- ") {
            let item = trimmed.trim_start_matches("- ");
            let paths = item_paths(item);
            if names_new_files(item) {
                task.new_files.extend(paths.iter().cloned());
            }
            task.file_scope.extend(paths);
            continue;
        }
        files_mode = false;
        task.body.push_str(trimmed);
        task.body.push('\n');
    }

    if tasks.is_empty() {
        return Err(PlanParseError::NoTasks);
    }
    let mut seen = std::collections::BTreeSet::new();
    for t in &tasks {
        if !seen.insert(t.number) {
            return Err(PlanParseError::DuplicateTask(t.number));
        }
    }
    let numbers: Vec<u32> = tasks.iter().map(|t| t.number).collect();
    for (i, t) in tasks.iter_mut().enumerate() {
        t.depends_on = match &explicit[i] {
            Some(list) => list.clone(),
            None if i > 0 && !t.parallel => vec![numbers[i - 1]],
            None => Vec::new(),
        };
        for on in &t.depends_on {
            if !numbers.contains(on) {
                return Err(PlanParseError::UnknownDependency {
                    task: t.number,
                    on: *on,
                });
            }
        }
        t.body = t.body.trim().to_string();
        for s in &mut t.file_scope {
            *s = s.trim().to_string();
        }
    }
    let title = title.unwrap_or_else(|| tasks[0].title.clone());
    ignored.retain(|section| section.count > 0);
    Ok(ParsedPlan {
        title,
        goal,
        tasks,
        ignored,
    })
}

/// Which markdown dialect to parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlanFormat {
    /// Detect: spec-kit when `- [ ] T001 …` lines are present, md-tasks otherwise.
    Auto,
    /// `### Task N: Title` with Files/checkbox blocks (superpowers writing-plans and similar).
    MdTasks,
    /// GitHub spec-kit `tasks.md`: `- [ ] T001 [P] Description in path/a.rs, path/b.rs`.
    SpecKit,
}

impl std::str::FromStr for PlanFormat {
    type Err = crate::model::ParseEnumError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(PlanFormat::Auto),
            "md-tasks" => Ok(PlanFormat::MdTasks),
            "spec-kit" => Ok(PlanFormat::SpecKit),
            _ => Err(crate::model::ParseEnumError {
                kind: "plan format",
                value: s.to_string(),
            }),
        }
    }
}

fn spec_kit_task_number(line: &str) -> Option<(u32, &str)> {
    let t = line.trim();
    let rest = t
        .strip_prefix("- [ ]")
        .or_else(|| t.strip_prefix("- [x]"))
        .or_else(|| t.strip_prefix("- [X]"))?
        .trim_start();
    let rest = rest.strip_prefix('T')?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() < 2 {
        return None;
    }
    Some((digits.parse().ok()?, rest[digits.len()..].trim_start()))
}

pub fn detect_format(md: &str) -> PlanFormat {
    if md.lines().any(|l| spec_kit_task_number(l).is_some()) {
        PlanFormat::SpecKit
    } else {
        PlanFormat::MdTasks
    }
}

pub fn parse_plan(md: &str, format: PlanFormat) -> Result<ParsedPlan, PlanParseError> {
    match format {
        PlanFormat::Auto => parse_plan(md, detect_format(md)),
        PlanFormat::MdTasks => parse_md_tasks(md),
        PlanFormat::SpecKit => parse_spec_kit(md),
    }
}

fn looks_like_path(tok: &str) -> bool {
    let t = tok.trim_matches(|c: char| c == '`' || c == ',' || c == ';' || c == ')' || c == '(');
    !t.is_empty()
        && !t.contains(' ')
        && (t.contains('/')
            || t.rsplit_once('.')
                .map(|(a, ext)| {
                    !a.is_empty()
                        && (1..=5).contains(&ext.len())
                        && ext.chars().all(|c| c.is_ascii_alphanumeric())
                })
                .unwrap_or(false))
}

/// "Configure linting in .clippy.toml and rustfmt.toml" → ("Configure linting", [".clippy.toml", "rustfmt.toml"])
fn split_description(desc: &str) -> (String, Vec<String>) {
    let desc = desc.trim().trim_end_matches('.');
    if let Some(i) = desc.rfind(" in ") {
        let tail = &desc[i + 4..];
        let toks: Vec<String> = tail
            .split([',', ';'])
            .flat_map(|part| part.split(" and "))
            .map(|t| t.trim().trim_matches('`').to_string())
            .filter(|t| !t.is_empty())
            .collect();
        if !toks.is_empty() && toks.iter().all(|t| looks_like_path(t)) {
            return (
                desc[..i].trim().to_string(),
                toks.into_iter().map(|t| t.replace('\\', "/")).collect(),
            );
        }
    }
    let paths: Vec<String> = desc
        .split_whitespace()
        .filter(|t| looks_like_path(t))
        .map(|t| {
            t.trim_matches(|c: char| c == '`' || c == ',' || c == ';')
                .replace('\\', "/")
        })
        .collect();
    (desc.to_string(), paths)
}

/// Parses a GitHub spec-kit `tasks.md`.
///
/// Dependencies: a task depends on the previous task of its phase; consecutive `[P]` tasks share the
/// dependencies of the first one in their group; the first task of a phase depends on every task of
/// the previous phase. Lines `- T005 depends on T003, T004` in a `## Dependencies` section override.
pub fn parse_spec_kit(md: &str) -> Result<ParsedPlan, PlanParseError> {
    let mut title: Option<String> = None;
    let mut tasks: Vec<DraftTask> = Vec::new();
    let mut phases: Vec<Vec<u32>> = Vec::new();
    let mut phase_name = String::new();
    let mut in_deps = false;
    let mut explicit: std::collections::BTreeMap<u32, Vec<u32>> = std::collections::BTreeMap::new();
    let mut prev_in_phase: Option<(u32, bool, Vec<u32>)> = None; // (number, parallel, deps)

    for raw in md.lines() {
        let line = raw.trim_end();
        let t = line.trim();
        if title.is_none() {
            if let Some(h) = t.strip_prefix("# ") {
                title = Some(h.trim().to_string());
                continue;
            }
        }
        if let Some(h) = t.strip_prefix("## ") {
            let h = h.trim();
            in_deps = h.to_ascii_lowercase().starts_with("dependenc");
            if !in_deps {
                phase_name = h.to_string();
                phases.push(Vec::new());
                prev_in_phase = None;
            }
            continue;
        }
        if in_deps {
            let lower = t.to_ascii_lowercase();
            if lower.contains("depends on") {
                let nums = numbers_in(t);
                if let Some((first, rest)) = nums.split_first() {
                    explicit.insert(*first, rest.to_vec());
                }
            }
            continue;
        }
        let Some((number, rest)) = spec_kit_task_number(t) else {
            continue;
        };
        let (parallel, desc) = match rest.strip_prefix("[P]").or_else(|| rest.strip_prefix("[p]")) {
            Some(d) => (true, d.trim()),
            None => (false, rest),
        };
        let (title_txt, scope) = split_description(desc);
        if phases.is_empty() {
            phases.push(Vec::new());
        }
        let deps: Vec<u32> = match &prev_in_phase {
            Some((_, prev_par, prev_deps)) if parallel && *prev_par => prev_deps.clone(),
            Some((n, _, _)) => vec![*n],
            None => phases.iter().rev().nth(1).cloned().unwrap_or_default(),
        };
        phases.last_mut().expect("phase").push(number);
        prev_in_phase = Some((number, parallel, deps.clone()));
        tasks.push(DraftTask {
            number,
            title: title_txt.clone(),
            body: phase_name.clone(),
            file_scope: scope,
            new_files: Vec::new(),
            acceptance: vec![format!("T{number:03} done: {title_txt}")],
            depends_on: deps,
            parallel,
            estimate: None,
        });
    }
    if tasks.is_empty() {
        return Err(PlanParseError::NoTasks);
    }
    let mut seen = std::collections::BTreeSet::new();
    for t in &tasks {
        if !seen.insert(t.number) {
            return Err(PlanParseError::DuplicateTask(t.number));
        }
    }
    let numbers: Vec<u32> = tasks.iter().map(|t| t.number).collect();
    for t in &mut tasks {
        if let Some(e) = explicit.get(&t.number) {
            t.depends_on = e.clone();
        }
        for on in &t.depends_on {
            if !numbers.contains(on) {
                return Err(PlanParseError::UnknownDependency {
                    task: t.number,
                    on: *on,
                });
            }
        }
    }
    Ok(ParsedPlan {
        title: title.unwrap_or_else(|| tasks[0].title.clone()),
        goal: None,
        tasks,
        ignored: Vec::new(),
    })
}

/// What can be wrong with a plan and found without a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanWarningKind {
    NoCriteria,
    UnmatchedPattern,
    SharedFiles,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanWarning {
    pub kind: PlanWarningKind,
    /// Task numbers of the plan: one, or the two that share files.
    pub tasks: Vec<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
}

impl std::fmt::Display for PlanWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tasks: Vec<String> = self.tasks.iter().map(u32::to_string).collect();
        let tasks = tasks.join(" and ");
        match self.kind {
            PlanWarningKind::NoCriteria => write!(f, "task {tasks} has no acceptance criteria"),
            PlanWarningKind::UnmatchedPattern => write!(
                f,
                "task {tasks}: `{}` matches no tracked file and is not listed as new",
                self.pattern.as_deref().unwrap_or_default()
            ),
            PlanWarningKind::SharedFiles => {
                write!(f, "tasks {tasks} share files and neither depends on the other")
            }
        }
    }
}

/// Whether task `from` depends on task `on`, directly or through other tasks.
fn depends_on(tasks: &[DraftTask], from: u32, on: u32) -> bool {
    let mut seen = BTreeSet::new();
    let mut stack = vec![from];
    while let Some(number) = stack.pop() {
        for t in tasks.iter().filter(|t| t.number == number) {
            for &d in &t.depends_on {
                if d == on {
                    return true;
                }
                if seen.insert(d) {
                    stack.push(d);
                }
            }
        }
    }
    false
}

/// Whether the `new_files` entry `new` stands for `path`: it is that path, or a glob that matches it.
fn creates(new: &str, path: &String) -> bool {
    let everything = ["**".to_string()];
    new == path
        || scopes_conflict(&[new.to_string()], &everything, std::slice::from_ref(path), &[]).unwrap_or(false)
}

/// Checks `plan` against the `tracked` files of the repository; `None` when there is no repository to
/// ask, which leaves the patterns unchecked. Patterns are compared as the scheduler compares scopes,
/// over the tracked files, the new files of every task and the scope entries those new files cover.
pub fn check_plan(plan: &ParsedPlan, tracked: Option<&[String]>) -> Vec<PlanWarning> {
    let new_files: BTreeSet<&String> = plan.tasks.iter().flat_map(|t| &t.new_files).collect();
    // a scope entry under a new glob (`crates/tea/**`) names a file that is going to exist
    let planned: BTreeSet<&String> = plan
        .tasks
        .iter()
        .flat_map(|t| &t.file_scope)
        .filter(|p| new_files.iter().any(|new| creates(new, p)))
        .collect();
    let mut files: Vec<String> = tracked.unwrap_or_default().to_vec();
    files.extend(new_files.iter().chain(&planned).map(|f| (*f).clone()));
    let everything = ["**".to_string()];
    let warning = |kind, tasks: &[u32], pattern: Option<&String>| PlanWarning {
        kind,
        tasks: tasks.to_vec(),
        pattern: pattern.cloned(),
    };

    let mut out = Vec::new();
    for t in &plan.tasks {
        if t.acceptance.iter().all(|a| a.trim().is_empty()) {
            out.push(warning(PlanWarningKind::NoCriteria, &[t.number], None));
        }
        if tracked.is_none() {
            continue;
        }
        let mut seen = BTreeSet::new();
        for p in t.file_scope.iter().filter(|p| seen.insert(*p)) {
            // a glob the scheduler cannot read matches nothing
            let matched = planned.contains(p)
                || scopes_conflict(std::slice::from_ref(p), &everything, &files, &[]).unwrap_or(false);
            if !matched {
                out.push(warning(PlanWarningKind::UnmatchedPattern, &[t.number], Some(p)));
            }
        }
    }
    for (i, a) in plan.tasks.iter().enumerate() {
        for b in &plan.tasks[i + 1..] {
            // an empty scope conflicts with everything for the scheduler, but names no file
            if a.file_scope.is_empty()
                || b.file_scope.is_empty()
                || depends_on(&plan.tasks, a.number, b.number)
                || depends_on(&plan.tasks, b.number, a.number)
            {
                continue;
            }
            if scopes_conflict(&a.file_scope, &b.file_scope, &files, &[]).unwrap_or(false) {
                out.push(warning(PlanWarningKind::SharedFiles, &[a.number, b.number], None));
            }
        }
    }
    out
}

/// What the PRD's open questions add up to.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OpenQuestions {
    pub open_questions: usize,
    pub blocking_questions: usize,
}

/// The words of a line without the Markdown around them: emphasis and code marks anywhere, heading,
/// quote and list markers in front.
fn plain(line: &str) -> String {
    let text = line.replace(['*', '`'], "");
    let text = text.trim_start_matches([' ', '\t', '#', '>', '-', '+']);
    let after_digits = text.trim_start_matches(|c: char| c.is_ascii_digit());
    // the `1.` or `1)` of a numbered list
    let item = after_digits.strip_prefix(['.', ')']);
    item.unwrap_or(text).trim().to_string()
}

/// `Q12: …` → 12; not `Q1 2027` (a quarter) and not `Q3revenue`.
fn question_id(text: &str) -> Option<u32> {
    let rest = text.strip_prefix('Q')?;
    let tail = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let id = rest[..rest.len() - tail.len()].parse().ok()?;
    let glued = tail.starts_with(char::is_alphanumeric);
    let quarter = tail.trim_start().starts_with(|c: char| c.is_ascii_digit());
    (!glued && !quarter).then_some(id)
}

/// `Blocks: yes (US-01)` → `Some(true)`; `None` for anything that is neither `yes` nor `no`.
fn blocks_marker(text: &str) -> Option<bool> {
    let (label, value) = text.split_once(':')?;
    if !label.trim().eq_ignore_ascii_case("blocks") {
        return None;
    }
    let word: String = value
        .trim_start()
        .chars()
        .take_while(|c| c.is_alphabetic())
        .collect();
    match word.to_ascii_lowercase().as_str() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Counts the open questions of a PRD in the form the shipped `idea-to-prd` prompt asks for: an entry
/// starts a line with its identifier (`### Q1: …`) and has a `Blocks: yes` or `Blocks: no` line, both
/// the same in every language. An entry without a readable marker counts as blocking, so that a
/// badly written question is never reported as safe to skip.
pub fn count_open_questions(md: &str) -> OpenQuestions {
    // identifier → what its marker says
    let mut entries: BTreeMap<u32, Option<bool>> = BTreeMap::new();
    let mut current = None;
    let mut open_fence = None;
    for line in md.lines() {
        toggle_fence(&mut open_fence, line);
        if open_fence.is_some() {
            continue;
        }
        let text = plain(line);
        if let Some(id) = question_id(&text) {
            entries.entry(id).or_default();
            current = Some(id);
        } else if let (Some(id), Some(blocks)) = (current, blocks_marker(&text)) {
            let marker = entries.entry(id).or_default();
            *marker = Some(blocks || *marker == Some(true));
        }
    }
    OpenQuestions {
        open_questions: entries.len(),
        blocking_questions: entries.values().filter(|m| **m != Some(false)).count(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = r#"# Greeting Feature Implementation Plan

> **For agentic workers:** use the usual skills.

**Goal:** Ship a greet() function with tests.

**Architecture:** one crate.

## Tasks

### Task 1: Scaffold module

**Files:**
- Create: `src/greet.rs`
- Modify: `src/lib.rs:1-10`
- Test: `tests/greet.rs`

- [ ] **Step 1: Write the failing test**
- [ ] **Step 2: Implement `greet(name) -> String`**

Some prose about the task.

### Task 2: Docs [parallel]

**Files:**
- Create: docs/greet.md

- [ ] write the doc page

### Task 3: Release notes

**Depends on:** Task 1, Task 2

- Files: `CHANGELOG.md`, `README.md`
- [ ] changelog entry
"#;

    #[test]
    fn parses_title_goal_and_tasks() {
        let p = parse_md_tasks(PLAN).unwrap();
        assert_eq!(p.title, "Greeting Feature Implementation Plan");
        assert_eq!(p.goal.as_deref(), Some("Ship a greet() function with tests."));
        assert_eq!(p.tasks.len(), 3);
        let t1 = &p.tasks[0];
        assert_eq!(t1.number, 1);
        assert_eq!(t1.title, "Scaffold module");
        assert_eq!(
            t1.file_scope,
            vec!["src/greet.rs", "src/lib.rs", "tests/greet.rs"]
        );
        assert_eq!(
            t1.acceptance,
            vec!["Write the failing test", "Implement `greet(name) -> String`"]
        );
        assert!(t1.body.contains("Some prose about the task."));
        assert!(!t1.parallel);
        assert!(t1.depends_on.is_empty(), "first task has nothing before it");
    }

    #[test]
    fn parallel_tag_and_explicit_deps() {
        let p = parse_md_tasks(PLAN).unwrap();
        let t2 = &p.tasks[1];
        assert_eq!(t2.title, "Docs");
        assert!(t2.parallel);
        assert_eq!(t2.file_scope, vec!["docs/greet.md"]);
        assert!(
            t2.depends_on.is_empty(),
            "[parallel] drops the implicit dependency on task 1"
        );
        let t3 = &p.tasks[2];
        assert_eq!(t3.depends_on, vec![1, 2]);
        assert_eq!(t3.file_scope, vec!["CHANGELOG.md", "README.md"]);
        assert_eq!(t3.acceptance, vec!["changelog entry"]);
    }

    #[test]
    fn implicit_chain_without_tags() {
        let md = "# P\n\n## Task 1: A\n- [ ] a\n\n## Task 2: B\n- [ ] b\n\n## Task 3: C\n- [ ] c\n";
        let p = parse_md_tasks(md).unwrap();
        assert_eq!(p.tasks[1].depends_on, vec![1]);
        assert_eq!(p.tasks[2].depends_on, vec![2]);
    }

    #[test]
    fn errors_without_tasks_or_with_duplicate_numbers_or_unknown_deps() {
        assert!(matches!(
            parse_md_tasks("# Just a title\n\ntext\n").unwrap_err(),
            PlanParseError::NoTasks
        ));
        let dup = "# P\n## Task 1: A\n## Task 1: B\n";
        assert!(matches!(
            parse_md_tasks(dup).unwrap_err(),
            PlanParseError::DuplicateTask(1)
        ));
        let bad = "# P\n## Task 1: A\n**Depends on:** Task 7\n";
        assert!(matches!(
            parse_md_tasks(bad).unwrap_err(),
            PlanParseError::UnknownDependency { task: 1, on: 7 }
        ));
    }

    #[test]
    fn title_falls_back_to_first_task_when_no_h1() {
        let p = parse_md_tasks("## Task 1: Only\n- [ ] x\n").unwrap();
        assert_eq!(p.title, "Only");
        assert!(p.goal.is_none());
    }

    /// The scope of a one-task plan whose Files block has these list items.
    fn scope_of(items: &[&str]) -> Vec<String> {
        let list: String = items.iter().map(|i| format!("- {i}\n")).collect();
        let md = format!("## Task 1: A\n**Files:**\n{list}");
        parse_md_tasks(&md).unwrap().tasks.remove(0).file_scope
    }

    /// The scope of a one-task plan with this single line under the heading.
    fn scope_of_line(line: &str) -> Vec<String> {
        let md = format!("## Task 1: A\n{line}\n");
        parse_md_tasks(&md).unwrap().tasks.remove(0).file_scope
    }

    #[test]
    fn bold_around_a_whole_path_is_removed() {
        assert_eq!(
            scope_of(&[
                "**src/a.rs**",
                "**`src/b.rs`**",
                "`**src/c.rs**`",
                "Create: **src/d.rs**",
                "**src/e.rs:3-9**",
            ]),
            ["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs", "src/e.rs"]
        );
        for line in [
            "**Files:** src/a.rs",
            "**Files**: src/a.rs",
            "**Files: src/a.rs**",
            "- **Files:** `src/a.rs`",
        ] {
            assert_eq!(scope_of_line(line), ["src/a.rs"], "{line}");
        }
    }

    #[test]
    fn glob_stars_stay_in_paths() {
        let globs = ["assets/**", "**/*.rs", "assets/*.css", "**/target/**", "docs/*"];
        assert_eq!(scope_of(&globs), globs);
        assert_eq!(
            scope_of(&[
                "`src/**/mod.rs`",
                "`**/*.md`",
                "Modify: **/*.toml",
                "**assets/****",
            ]),
            ["src/**/mod.rs", "**/*.md", "**/*.toml", "assets/**"]
        );
        for line in [
            "Files: **/*.rs, assets/**",
            "**Files:** **/*.rs, assets/**",
            "**Files**: **/*.rs, assets/**",
        ] {
            assert_eq!(scope_of_line(line), ["**/*.rs", "assets/**"], "{line}");
        }
    }

    #[test]
    fn a_glob_after_a_bold_label_that_covers_the_whole_line_keeps_its_stars() {
        assert_eq!(scope_of_line("**Files: **/*.rs**"), ["**/*.rs"]);
        assert_eq!(
            scope_of_line("**Files: **/docs/**, src/a.rs**"),
            ["**/docs/**", "src/a.rs"]
        );
    }

    #[test]
    fn a_path_of_only_stars_is_not_a_path() {
        assert_eq!(
            scope_of(&["*", "**", "****", "`**`", "Create: **", "src/a.rs"]),
            ["src/a.rs"]
        );
        assert_eq!(scope_of_line("Files: **, *, src/a.rs"), ["src/a.rs"]);
    }

    #[test]
    fn a_path_that_starts_like_a_label_is_still_a_path() {
        let paths = [
            "tests/**",
            "addons/x.rs",
            "editor.rs",
            "modify.rs",
            "files/list.txt",
            "files.toml",
            "**/files/**",
        ];
        assert_eq!(scope_of(&paths), paths);
        assert_eq!(
            scope_of(&["tests/a.rs:12-30", "files/b.rs:7", "**files/c.rs**"]),
            ["tests/a.rs", "files/b.rs", "files/c.rs"]
        );
    }

    #[test]
    fn a_labelled_item_gives_only_its_paths() {
        assert_eq!(
            scope_of(&[
                "**Create:** `src/a.rs`",
                "**Test**: tests/a.rs",
                "Modify (small): src/b.rs",
                "Tests:tests/b.rs",
            ]),
            ["src/a.rs", "tests/a.rs", "src/b.rs", "tests/b.rs"]
        );
        // a Files heading may come without a colon, also with a slash or a dot further on
        for heading in [
            "**Files**",
            "Files to touch",
            "**Files to create/modify**",
            "Files (new and changed.)",
        ] {
            let md = format!("## Task 1: A\n{heading}\n- src/a.rs\n");
            let p = parse_md_tasks(&md).unwrap();
            assert_eq!(p.tasks[0].file_scope, ["src/a.rs"], "{heading}");
        }
    }

    #[test]
    fn a_keyword_followed_by_a_space_is_a_label_too() {
        assert_eq!(
            scope_of(&[
                "Create `src/a.rs`",
                "**Modify** src/b.rs",
                "**Test `tests/c.rs`**",
                "Add src/d.rs, src/e.rs",
            ]),
            ["src/a.rs", "src/b.rs", "tests/c.rs", "src/d.rs", "src/e.rs"]
        );
        // prose after the keyword gives no path, as before this branch
        assert_eq!(
            scope_of(&[
                "Create a new helper in src/a.rs",
                "Modify (small) src/b.rs",
                "src/c.rs",
            ]),
            ["src/c.rs"]
        );
    }

    #[test]
    fn a_name_that_starts_with_files_is_not_a_files_heading() {
        // `filesystem.rs` would swallow the list below as a Files block
        let md = "## Task 1: A\n- filesystem.rs\n- src/a.rs\n- [ ] done\n";
        let p = parse_md_tasks(md).unwrap();
        assert!(p.tasks[0].file_scope.is_empty(), "{:?}", p.tasks[0].file_scope);
        assert!(p.tasks[0].body.contains("src/a.rs"), "{}", p.tasks[0].body);
    }

    /// Tasks at `###`, with a deeper heading inside one and higher ones after them.
    const SECTIONS: &str = "# P

## Tasks

### Task 1: Parser
- [ ] parse the header

#### Edge cases
Empty input stays empty.
- [ ] handle empty input

## Rollout

Ship it on a quiet day.
- [ ] tell the team
- [x] watch the graphs

### Task 2: Printer
- [ ] print the header

# Appendix
- [ ] archive the notes
";

    #[test]
    fn a_heading_of_the_same_or_a_higher_level_ends_the_task() {
        let p = parse_md_tasks(SECTIONS).unwrap();
        assert_eq!(p.tasks.len(), 2);
        let (t1, t2) = (&p.tasks[0], &p.tasks[1]);
        assert_eq!(t1.acceptance, ["parse the header", "handle empty input"]);
        assert!(t1.body.contains("#### Edge cases"), "{}", t1.body);
        assert!(t1.body.contains("Empty input stays empty."), "{}", t1.body);
        assert!(!t1.body.contains("quiet day"), "{}", t1.body);
        assert_eq!(t2.acceptance, ["print the header"]);
        assert_eq!(t2.body, "");
        assert_eq!(t2.depends_on, [1], "the implicit chain crosses a section");
    }

    #[test]
    fn a_section_heading_ends_a_task_at_level_two() {
        let md = "## Task 1: A\n- [ ] a\n### Detail\n- [ ] a2\n## Notes\n- [ ] n\n## Task 2: B\n- [ ] b\n";
        let p = parse_md_tasks(md).unwrap();
        assert_eq!(p.tasks[0].acceptance, ["a", "a2"]);
        assert_eq!(p.tasks[1].acceptance, ["b"]);
    }

    #[test]
    fn a_hash_line_that_is_not_a_heading_stays_in_the_task() {
        let md = "### Task 1: A
```bash
# build first
## still code
```
~~~~text
# inside tildes
~~~
# still inside: the closing fence is shorter than the opening one
~~~~
#hashtag
    # indented code
- [ ] after the code
";
        let p = parse_md_tasks(md).unwrap();
        let t = &p.tasks[0];
        assert_eq!(t.acceptance, ["after the code"]);
        assert!(t.body.contains("# build first"), "{}", t.body);
        assert!(t.body.contains("#hashtag"), "{}", t.body);
        assert!(t.body.contains("# indented code"), "{}", t.body);
    }

    #[test]
    fn an_unclosed_fence_does_not_reach_into_the_next_task() {
        let md = "### Task 1: A\n```\n\n### Task 2: B\n- [ ] b\n## Notes\n- [ ] n\n";
        let p = parse_md_tasks(md).unwrap();
        assert_eq!(p.tasks[1].acceptance, ["b"]);
    }

    fn ignored(heading: &str, count: usize) -> IgnoredCheckboxes {
        IgnoredCheckboxes {
            heading: heading.into(),
            count,
        }
    }

    #[test]
    fn checkboxes_outside_any_task_are_counted_by_heading() {
        let p = parse_md_tasks(SECTIONS).unwrap();
        assert_eq!(p.ignored, [ignored("## Rollout", 2), ignored("# Appendix", 1)]);
    }

    #[test]
    fn checkboxes_before_the_first_task_are_counted_too() {
        let md = "# Plan

**Goal:** Ship it.

## Prerequisites
- [ ] install the toolchain
- [x] clone the repo

### Task 1: A
- [ ] a
";
        let p = parse_md_tasks(md).unwrap();
        assert_eq!(p.title, "Plan");
        assert_eq!(p.goal.as_deref(), Some("Ship it."));
        assert_eq!(p.tasks[0].acceptance, ["a"]);
        assert_eq!(p.ignored, [ignored("## Prerequisites", 2)]);

        // under the title, and with no heading at all above them
        let p = parse_md_tasks("# Plan\n- [ ] x\n### Task 1: A\n").unwrap();
        assert_eq!(p.ignored, [ignored("# Plan", 1)]);
        let p = parse_md_tasks("- [ ] x\n- [ ] y\n### Task 1: A\n").unwrap();
        assert_eq!(p.ignored, [ignored("(no heading)", 2)]);
        // none: nothing to report
        assert!(parse_md_tasks("# Plan\n\n## Notes\ntext\n### Task 1: A\n")
            .unwrap()
            .ignored
            .is_empty());
    }

    #[test]
    fn the_nearest_heading_is_named_and_one_without_checkboxes_is_not() {
        let md = "### Task 1: A
## Quiet
no boxes here
## Rollout
### Staging
- [X] one
```sh
# not a heading
```
- [ ] two
";
        let p = parse_md_tasks(md).unwrap();
        assert_eq!(p.ignored, [ignored("### Staging", 2)]);
    }

    const SPEC_KIT: &str = r#"# Tasks: Hello CLI

**Input**: Design documents from specs/001-hello/

## Phase 3.1: Setup
- [ ] T001 Create project structure per implementation plan in src/main.rs
- [ ] T002 [P] Configure linting in .clippy.toml and rustfmt.toml

## Phase 3.2: Tests First (TDD)
- [ ] T003 [P] Contract test for greet in tests/greet.rs
- [ ] T004 [P] Integration test for cli in tests/cli.rs

## Phase 3.3: Core
- [ ] T005 Implement greet and main in src/lib.rs, src/main.rs

## Dependencies
- T005 depends on T003, T004
- Tests (T003-T004) before implementation (T005)
"#;

    #[test]
    fn spec_kit_tasks_parse_with_parallel_groups_and_phases() {
        let p = parse_spec_kit(SPEC_KIT).unwrap();
        assert_eq!(p.title, "Tasks: Hello CLI");
        assert_eq!(p.tasks.len(), 5);
        let t = |n: u32| p.tasks.iter().find(|t| t.number == n).unwrap();
        assert_eq!(t(1).title, "Create project structure per implementation plan");
        assert_eq!(t(1).file_scope, vec!["src/main.rs"]);
        assert!(!t(1).parallel);
        assert!(t(1).depends_on.is_empty());
        assert_eq!(t(2).file_scope, vec![".clippy.toml", "rustfmt.toml"]);
        assert!(t(2).parallel);
        assert_eq!(
            t(2).depends_on,
            vec![1],
            "a [P] task still follows the previous sequential task"
        );
        assert_eq!(
            t(3).depends_on,
            vec![1, 2],
            "new phase waits for the whole previous phase"
        );
        assert_eq!(t(4).depends_on, vec![1, 2]);
        assert_eq!(t(5).depends_on, vec![3, 4], "explicit Dependencies section wins");
        assert_eq!(t(5).file_scope, vec!["src/lib.rs", "src/main.rs"]);
        assert_eq!(t(3).body, "Phase 3.2: Tests First (TDD)");
        assert_eq!(
            t(1).acceptance,
            vec!["T001 done: Create project structure per implementation plan"]
        );
    }

    #[test]
    fn spec_kit_errors_and_detection() {
        assert!(matches!(
            parse_spec_kit(
                "# nothing
"
            )
            .unwrap_err(),
            PlanParseError::NoTasks
        ));
        assert!(matches!(
            parse_spec_kit(
                "- [ ] T001 a
- [ ] T001 b
"
            )
            .unwrap_err(),
            PlanParseError::DuplicateTask(1)
        ));
        assert_eq!(detect_format(SPEC_KIT), PlanFormat::SpecKit);
        assert_eq!(detect_format(PLAN), PlanFormat::MdTasks);
        assert_eq!(detect_format("random text"), PlanFormat::MdTasks);
        let via_any = parse_plan(SPEC_KIT, PlanFormat::Auto).unwrap();
        assert_eq!(via_any.tasks.len(), 5);
        assert_eq!(parse_plan(PLAN, PlanFormat::Auto).unwrap().tasks.len(), 3);
        assert!(parse_plan(PLAN, PlanFormat::SpecKit).is_err());
    }

    fn questions(open_questions: usize, blocking_questions: usize) -> OpenQuestions {
        OpenQuestions {
            open_questions,
            blocking_questions,
        }
    }

    #[test]
    fn every_form_of_the_blocks_marker_is_read() {
        for marker in [
            "Blocks: no",
            "blocks: No",
            "**Blocks:** no",
            "**Blocks**: no",
            "**Blocks: no**",
            "- Blocks: no",
            "* **Blocks:** no",
            "`Blocks: no`",
            "   Blocks: no.",
            "Blocks: no (US-02 can start)",
        ] {
            let no = format!("### Q1: Which format?\n{marker}\n");
            assert_eq!(count_open_questions(&no), questions(1, 0), "{marker}");
            let yes = no.replace("No", "Yes").replace(" no", " yes");
            assert_eq!(count_open_questions(&yes), questions(1, 1), "{marker}");
        }
    }

    #[test]
    fn every_form_of_a_question_identifier_is_read() {
        for first in [
            "### Q1: Which format?",
            "#### Q1 — Which format?",
            "Q1: Which format?",
            "Q1. Which format?",
            "- Q1) Which format?",
            "- **Q1** Which format?",
            "**Q1:** Which format?",
            "1. **Q1** – Which format?",
            "Q1",
        ] {
            let md = format!("{first}\nBlocks: no\n");
            assert_eq!(count_open_questions(&md), questions(1, 0), "{first}");
        }
    }

    #[test]
    fn questions_are_counted_once_each_whatever_the_language() {
        let md = "# P

Format daty [OPEN Q1], limit [OPEN Q2].
Q2: see the last section.

## Otwarte pytania
### Q1: Jaki format?
Dlaczego to ważne: eksport.
Blocks: yes — US-01

### Q2: Jaki limit?
Blocks: no

### Q10: Kto może kasować?
Blocks: yes
";
        assert_eq!(count_open_questions(md), questions(3, 2));
    }

    #[test]
    fn a_question_without_a_readable_marker_counts_as_blocking() {
        for md in [
            "### Q1: Which format?\n",
            "### Q1: Which format?\nIt blocks US-01.\n",
            "### Q1: Which format?\nBlocks: US-01\n",
            "### Q1: Which format?\nBlocks: nothing yet\n",
        ] {
            assert_eq!(count_open_questions(md), questions(1, 1), "{md}");
        }
    }

    #[test]
    fn a_later_no_does_not_clear_a_yes() {
        let md = "### Q1: Which format?\nBlocks: yes\n\n## Summary\nQ1: see above.\nBlocks: no\n";
        assert_eq!(count_open_questions(md), questions(1, 1));
    }

    #[test]
    fn text_that_only_looks_like_a_question_is_not_counted() {
        let md = "# P

Q1 2027 is the target.
Q3revenue and QA, Quality: high.
Settled, see [OPEN Q4].
| Q1 | 100 users |
```
Q5: inside a code sample
Blocks: yes
```
Blocks: yes
";
        assert_eq!(count_open_questions(md), questions(0, 0));
        assert_eq!(
            count_open_questions("# P\n\n## Open questions\nNone.\n"),
            questions(0, 0)
        );
    }
}
