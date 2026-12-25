//! `klobuk plan import <file.md>` and `klobuk plan new --from <idea.md>`.
//!
//! Both end in the same place: an epic plus one issue per task, with dependencies, file scopes and
//! acceptance criteria, each carrying a `source` marker so re-running is idempotent.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use klobuk_core::config::PlannerCfg;
use klobuk_core::plan::{check_plan, count_open_questions, IgnoredCheckboxes, OpenQuestions, PlanWarning};
use klobuk_core::*;
use klobuk_runtime::llm::{planner_from_config, Structured, StructuredRequest};
use klobuk_store::serve_pulse;
use serde::Serialize;
use serde_json::Value;

use super::method::{active_prompts, ActivePrompts};
use crate::cli::{Cli, PlanCmd};
use crate::ctx::{start_dir, Ctx, FACTORY_DIR};
use crate::git;
use crate::output::{AppError, ErrorCode, Rendered};

#[derive(Serialize)]
struct DryRun {
    dry_run: bool,
    title: String,
    goal: Option<String>,
    tasks: Vec<DraftTask>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ignored_checkboxes: Vec<IgnoredCheckboxes>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<PlanWarning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prd_path: Option<String>,
    /// `plan new` only: what the PRD leaves open.
    #[serde(flatten)]
    questions: Option<OpenQuestions>,
}

#[derive(Serialize)]
struct ImportResult {
    epic: Option<IssueId>,
    created: Vec<IssueId>,
    skipped: Vec<IssueId>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ignored_checkboxes: Vec<IgnoredCheckboxes>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<PlanWarning>,
    #[serde(skip_serializing_if = "Option::is_none")]
    slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prd_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cost_usd: Option<f64>,
    #[serde(flatten)]
    questions: Option<OpenQuestions>,
}

pub fn run(cli: &Cli, cmd: &PlanCmd) -> Result<Rendered, AppError> {
    match cmd {
        PlanCmd::Import {
            file,
            dry_run,
            no_epic,
            format,
        } => import(cli, file, *dry_run, *no_epic, *format),
        PlanCmd::New {
            from,
            dry_run,
            no_epic,
            slug,
        } => new(cli, from, *dry_run, *no_epic, slug.as_deref()),
    }
}

fn read_md(file: &Path) -> Result<String, AppError> {
    let raw = std::fs::read(file).map_err(|e| AppError::io(format!("{}: {e}", file.display())))?;
    let text = String::from_utf8(raw)
        .map_err(|_| AppError::validation(format!("{} is not UTF-8", file.display())))?;
    Ok(text.trim_start_matches('\u{feff}').replace("\r\n", "\n"))
}

/// One line per section whose checkboxes belong to no task; empty when there is none.
fn ignored_notes(ignored: &[IgnoredCheckboxes]) -> String {
    ignored
        .iter()
        .map(|s| {
            format!(
                "\nnote: ignored {} checkbox line(s) outside any task under `{}`",
                s.count, s.heading
            )
        })
        .collect()
}

/// What a reader of the plan should look at; none of it stops the plan. `root` is the repository whose
/// tracked files the file scopes are held against, when there is one.
fn warnings_of(plan: &ParsedPlan, root: Option<&Path>) -> Vec<PlanWarning> {
    let tracked = root.and_then(|r| git::tracked_files(r).ok());
    check_plan(plan, tracked.as_deref())
}

/// One line per warning; empty when there is none.
fn warning_notes(warnings: &[PlanWarning]) -> String {
    warnings.iter().map(|w| format!("\nwarning: {w}")).collect()
}

/// Asks the owner to deal with the PRD's open questions before the loop starts the tasks; empty when
/// it has none.
fn questions_note(questions: OpenQuestions, prd_path: &str) -> String {
    let OpenQuestions {
        open_questions,
        blocking_questions,
    } = questions;
    if open_questions == 0 {
        return String::new();
    }
    let answer = if blocking_questions > 0 {
        " and answer the blocking one(s)"
    } else {
        ""
    };
    format!(
        "\nnote: the PRD has {open_questions} open question(s), {blocking_questions} blocking. Read {prd_path}{answer} before you start the loop."
    )
}

/// `prd` is the PRD path and its open questions: `plan new` has them, `plan import` does not.
fn dry_run_view(
    plan: &ParsedPlan,
    warnings: Vec<PlanWarning>,
    prd: Option<(String, OpenQuestions)>,
) -> Result<Rendered, AppError> {
    let note = prd
        .as_ref()
        .map(|(path, questions)| questions_note(*questions, path))
        .unwrap_or_default();
    let (prd_path, questions) = prd.unzip();
    let text = format!(
        "{}\n{}\n{}{}{}{note}",
        plan.title,
        plan.goal.as_deref().unwrap_or(""),
        plan.tasks
            .iter()
            .map(|t| format!(
                "  Task {}: {} [deps {:?}] scope {:?}",
                t.number, t.title, t.depends_on, t.file_scope
            ))
            .collect::<Vec<_>>()
            .join("\n"),
        ignored_notes(&plan.ignored),
        warning_notes(&warnings)
    );
    Rendered::new(
        &DryRun {
            dry_run: true,
            title: plan.title.clone(),
            goal: plan.goal.clone(),
            tasks: plan.tasks.clone(),
            ignored_checkboxes: plan.ignored.clone(),
            warnings,
            prd_path,
            questions,
        },
        text,
    )
}

/// Creates the epic and the tasks of `plan`; issues whose `source` already exists are skipped.
fn create_from_plan(
    ctx: &Ctx,
    plan: &ParsedPlan,
    prefix: &str,
    no_epic: bool,
) -> Result<ImportResult, AppError> {
    let existing = ctx.store.list_issues(&IssueFilter::default())?;
    let by_source: BTreeMap<String, IssueId> = existing
        .iter()
        .filter_map(|i| i.source.clone().map(|s| (s, i.id.clone())))
        .collect();
    let epic = if no_epic {
        None
    } else {
        let src = format!("{prefix}#epic");
        match by_source.get(&src) {
            Some(id) => Some(id.clone()),
            None => Some(
                ctx.store
                    .create_issue(&NewIssue {
                        title: plan.title.clone(),
                        body: plan.goal.clone().unwrap_or_default(),
                        kind: IssueType::Epic,
                        source: Some(src),
                        ..NewIssue::default()
                    })?
                    .id,
            ),
        }
    };
    let mut ids: BTreeMap<u32, IssueId> = BTreeMap::new();
    let mut created = Vec::new();
    let mut skipped = Vec::new();
    for t in &plan.tasks {
        let src = format!("{prefix}#task-{}", t.number);
        if let Some(id) = by_source.get(&src) {
            ids.insert(t.number, id.clone());
            skipped.push(id.clone());
            continue;
        }
        let deps: Vec<IssueId> = t.depends_on.iter().filter_map(|n| ids.get(n).cloned()).collect();
        let issue = ctx.store.create_issue(&NewIssue {
            title: t.title.clone(),
            body: t.body.clone(),
            kind: IssueType::Task,
            parent_id: epic.clone(),
            file_scope: t.file_scope.clone(),
            acceptance: t
                .acceptance
                .iter()
                .map(|a| Acceptance {
                    text: a.clone(),
                    verify: None,
                    tick: None,
                })
                .collect(),
            estimate: t.estimate.clone(),
            source: Some(src),
            deps,
            ..NewIssue::default()
        })?;
        ids.insert(t.number, issue.id.clone());
        created.push(issue.id);
    }
    super::export::auto(ctx)?;
    Ok(ImportResult {
        epic,
        created,
        skipped,
        ignored_checkboxes: plan.ignored.clone(),
        warnings: Vec::new(),
        slug: None,
        prd_path: None,
        cost_usd: None,
        questions: None,
    })
}

fn import(
    cli: &Cli,
    file: &Path,
    dry_run: bool,
    no_epic: bool,
    format: PlanFormat,
) -> Result<Rendered, AppError> {
    let text = read_md(file)?;
    let plan = parse_plan(&text, format).map_err(|e| AppError::validation(e.to_string()))?;
    if dry_run {
        // a dry run needs no factory, so it finds the repository on its own
        let root = start_dir(cli).and_then(|dir| git::locate_root(&dir)).ok();
        return dry_run_view(&plan, warnings_of(&plan, root.as_deref()), None);
    }
    let ctx = Ctx::load(cli)?;
    let warnings = warnings_of(&plan, Some(&ctx.root));
    let prefix = file.to_string_lossy().replace('\\', "/");
    let mut res = create_from_plan(&ctx, &plan, &prefix, no_epic)?;
    res.warnings = warnings;
    let text = format!(
        "imported {}: {} created, {} skipped{}{}{}",
        plan.title,
        res.created.len(),
        res.skipped.len(),
        res.epic
            .as_ref()
            .map(|e| format!(", epic {e}"))
            .unwrap_or_default(),
        ignored_notes(&res.ignored_checkboxes),
        warning_notes(&res.warnings)
    );
    Rendered::new(&res, text)
}

pub fn slugify(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    let t = out.trim_end_matches('-').to_string();
    if t.is_empty() {
        "plan".into()
    } else {
        t.chars()
            .take(48)
            .collect::<String>()
            .trim_end_matches('-')
            .to_string()
    }
}

fn tasks_from_value(v: &Value) -> Result<ParsedPlan, AppError> {
    let epic_title = v
        .pointer("/epic/title")
        .and_then(Value::as_str)
        .unwrap_or("Plan")
        .to_string();
    let epic_body = v
        .pointer("/epic/body")
        .and_then(Value::as_str)
        .map(str::to_string);
    let arr = v
        .get("tasks")
        .and_then(Value::as_array)
        .ok_or_else(|| AppError::validation("issues output has no tasks"))?;
    let strs = |x: Option<&Value>| -> Vec<String> {
        x.and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    };
    let mut tasks = Vec::new();
    for (i, t) in arr.iter().enumerate() {
        tasks.push(DraftTask {
            number: t.get("number").and_then(Value::as_u64).unwrap_or(i as u64 + 1) as u32,
            title: t
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("untitled")
                .to_string(),
            body: t.get("body").and_then(Value::as_str).unwrap_or("").to_string(),
            file_scope: strs(t.get("file_scope")),
            new_files: strs(t.get("new_files")),
            acceptance: strs(t.get("acceptance")),
            depends_on: t
                .get("depends_on")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_u64).map(|n| n as u32).collect())
                .unwrap_or_default(),
            parallel: false,
            estimate: t.get("estimate").and_then(Value::as_str).map(str::to_string),
        });
    }
    let numbers: Vec<u32> = tasks.iter().map(|t| t.number).collect();
    for t in &tasks {
        for d in &t.depends_on {
            if !numbers.contains(d) {
                return Err(AppError::validation(format!(
                    "task {} depends on unknown task {d}",
                    t.number
                )));
            }
        }
    }
    Ok(ParsedPlan {
        title: epic_title,
        goal: epic_body,
        tasks,
        ignored: Vec::new(),
    })
}

/// The facts of a `claude -p` run that ended on a limit, read back from the `Protocol` message that
/// `klobuk_runtime::llm::parse_result` builds (`claude run ended with <subtype> after <n> turn(s),
/// $<cost>: <errors>`). A test feeds `parse_result` a real result object, so a reworded message fails
/// there instead of silently turning these errors back into a bare `backend` one.
struct StoppedRun<'a> {
    subtype: &'a str,
    turns: &'a str,
    cost: &'a str,
}

fn stopped_run(message: &str) -> Option<StoppedRun<'_>> {
    let rest = message.strip_prefix("claude run ended with ")?;
    let (subtype, rest) = rest.split_once(" after ")?;
    let (turns, rest) = rest.split_once(" turn(s), $")?;
    let (cost, _) = rest.split_once(':')?;
    Some(StoppedRun { subtype, turns, cost })
}

/// Where the artifacts of the steps that finished are, for the limit messages.
fn artifacts_note(plan_dir: Option<&Path>) -> String {
    match plan_dir {
        Some(dir) => format!(
            "The steps that finished kept their artifacts in {} (the stopped step wrote none); no issues were created.",
            dir.to_string_lossy().replace('\\', "/")
        ),
        None => "No step finished, so nothing was written under .factory/plan/ and no issues were created.".into(),
    }
}

/// Turns the failure of one planning step into an error. A step ends on a limit of `claude -p`
/// (`--max-budget-usd`, `--max-turns`, the retries for schema-valid output): each gets its own code,
/// names the step, what it cost, the configuration key and the command that changes it. There is no
/// wall-clock limit: `ClaudeCli` waits for the process without a timeout, so none can end a step.
fn step_error(
    step: &str,
    position: (usize, usize),
    cfg: &PlannerCfg,
    plan_dir: Option<&Path>,
    e: RuntimeError,
) -> AppError {
    let RuntimeError::Protocol(message) = &e else {
        return AppError::new(ErrorCode::Backend, e.to_string());
    };
    let Some(run) = stopped_run(message) else {
        return AppError::new(ErrorCode::Backend, e.to_string());
    };
    let (n, of) = position;
    let artifacts = artifacts_note(plan_dir);
    let (code, text) = match run.subtype {
        "error_max_budget_usd" => (
            ErrorCode::BudgetExceeded,
            format!(
                "planning step `{step}` ({n} of {of}) ran out of budget: it cost ${} after {} turn(s) and the limit is ${:.2} per step (`planner.budget_usd`). Raise it with `klobuk config set planner.budget_usd {}`, then run `klobuk plan new` again. {artifacts}",
                run.cost,
                run.turns,
                cfg.budget_usd,
                raised(cfg.budget_usd, 5.0)
            ),
        ),
        "error_max_turns" => (
            ErrorCode::TurnsExceeded,
            format!(
                "planning step `{step}` ({n} of {of}) ran out of turns: it used {} turn(s), cost ${}, and the limit is {} per step (`planner.max_turns`). Raise it with `klobuk config set planner.max_turns {}`, then run `klobuk plan new` again. {artifacts}",
                run.turns,
                run.cost,
                cfg.max_turns,
                raised(f64::from(cfg.max_turns), 15.0)
            ),
        ),
        "error_max_structured_output_retries" => (
            ErrorCode::OutputRetriesExceeded,
            format!(
                "planning step `{step}` ({n} of {of}) gave up: after {} turn(s) and ${} the model never produced output that matches the step's JSON schema, and Claude Code's retry limit for that is fixed. Run `klobuk plan new` again, or plan with a stronger model: `klobuk config set planner.model opus`. {artifacts}",
                run.turns, run.cost
            ),
        ),
        _ => return AppError::new(ErrorCode::Backend, e.to_string()),
    };
    AppError::new(code, text)
}

/// What one `klobuk plan new` says while it runs: events in the store, for the TUI and the log, and
/// the start and end of each step on stderr. A store that cannot take an event does not stop a plan
/// that costs money.
struct Progress<'a> {
    store: &'a dyn IssueStore,
    plan: String,
    dry_run: bool,
    quiet: bool,
    since: Instant,
    /// What the steps that ended cost.
    cost: f64,
    /// The step that failed: its name, and the error code its failure has.
    failed_step: Option<(String, ErrorCode)>,
}

impl<'a> Progress<'a> {
    fn new(store: &'a dyn IssueStore, plan: String, dry_run: bool, quiet: bool) -> Self {
        Progress {
            store,
            plan,
            dry_run,
            quiet,
            since: Instant::now(),
            cost: 0.0,
            failed_step: None,
        }
    }

    fn record(&self, event: PlanEvent) {
        if let Err(e) = self
            .store
            .append_event(&event.to_new_event(&self.plan, self.dry_run))
        {
            eprintln!("warning: the progress of the plan was not stored: {e}");
        }
    }

    fn say(&self, line: &str) {
        if !self.quiet {
            eprintln!("plan: {line}");
        }
    }

    fn step_started(&self, name: &str, (number, of): (usize, usize)) {
        self.say(&format!("step {number}/{of} `{name}` started"));
        self.record(PlanEvent::StepStarted {
            name: name.into(),
            number,
            of,
        });
    }

    fn step_ended(
        &mut self,
        name: &str,
        (number, of): (usize, usize),
        since: Instant,
        ok: bool,
        cost_usd: Option<f64>,
    ) {
        let seconds = since.elapsed().as_secs();
        self.cost += cost_usd.unwrap_or_default();
        let how = if ok { "done" } else { "failed" };
        let cost = cost_usd.map(|c| format!(", ${c:.3}")).unwrap_or_default();
        self.say(&format!("step {number}/{of} `{name}` {how} in {seconds} s{cost}"));
        self.record(PlanEvent::StepEnded {
            name: name.into(),
            number,
            of,
            ok,
            seconds,
            cost_usd,
        });
    }

    /// Stores how the plan ended. The text of an error may quote the planner, and so the idea: the
    /// event holds a sentence of its own and the command that helps.
    fn ended(&self, outcome: &Result<Planned, AppError>, cfg: &PlannerCfg) {
        let event = match outcome {
            Ok(done) => PlanEvent::Finished {
                epic: done.epic.clone(),
                created: done.created,
                skipped: done.skipped,
                seconds: self.since.elapsed().as_secs(),
                cost_usd: self.cost,
            },
            Err(e) => {
                let step = self.failed_step.as_ref();
                let (reason, command) = failure_words(e.code, step.map(|(name, _)| name.as_str()), cfg);
                PlanEvent::Failed {
                    code: serde_json::to_value(e.code)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_string))
                        .unwrap_or_default(),
                    reason,
                    command,
                }
            }
        };
        self.record(event);
    }
}

/// The limit a step that ran out is given next.
fn raised(current: f64, floor: f64) -> f64 {
    if current > 0.0 {
        current * 2.0
    } else {
        floor
    }
}

/// Why a plan failed, in words that quote nothing, and the command that helps.
fn failure_words(code: ErrorCode, step: Option<&str>, cfg: &PlannerCfg) -> (String, String) {
    let at = step.map(|s| format!("step `{s}` ")).unwrap_or_default();
    let (reason, command) = match code {
        ErrorCode::BudgetExceeded => (
            format!("{at}ran out of budget"),
            format!(
                "klobuk config set planner.budget_usd {}",
                raised(cfg.budget_usd, 5.0)
            ),
        ),
        ErrorCode::TurnsExceeded => (
            format!("{at}ran out of turns"),
            format!(
                "klobuk config set planner.max_turns {}",
                raised(f64::from(cfg.max_turns), 15.0)
            ),
        ),
        ErrorCode::OutputRetriesExceeded => (
            format!("{at}never produced output of its schema"),
            "klobuk config set planner.model opus".into(),
        ),
        _ if step.is_some() => (format!("{at}failed in the planner"), "klobuk doctor".into()),
        ErrorCode::Validation => (
            "the task list of the planner cannot be used".into(),
            "klobuk plan new".into(),
        ),
        _ => ("the plan could not be written".into(), "klobuk doctor".into()),
    };
    (reason, command)
}

/// What a plan that succeeded made.
struct Planned {
    rendered: Rendered,
    epic: Option<IssueId>,
    created: usize,
    skipped: usize,
}

/// What the prompt stages produced.
struct Staged {
    slug: String,
    prd_path: String,
    /// Of the PRD in `prd.md`; none when no stage wrote one.
    questions: OpenQuestions,
    cost: f64,
    last: Value,
}

/// Runs the prompt stages of `method` through `llm`, saving each stage's output under
/// `<root>/.factory/plan/<slug>/`. Each stage reads the previous stage's output (the idea for the
/// first one): its `prd_markdown` when it has one, the JSON otherwise. The last stage must yield the
/// task list.
fn run_stages(
    llm: &dyn Structured,
    root: &Path,
    cfg: &PlannerCfg,
    method: &ActivePrompts,
    idea: &str,
    slug: Option<&str>,
    progress: &mut Progress<'_>,
) -> Result<Staged, AppError> {
    let pretty = |v: &Value| serde_json::to_string_pretty(v).unwrap_or_default();
    let mut input = idea.to_string();
    let mut cost = 0.0;
    let mut dir: Option<(String, PathBuf)> = None;
    let mut prd_path = String::new();
    let mut questions = OpenQuestions::default();
    let mut last = Value::Null;
    for (i, stage) in method.stages.iter().enumerate() {
        let request = StructuredRequest {
            schema_name: stage.schema_name.clone(),
            instruction: stage.prompt.replace("{{language}}", &method.language),
            stdin: input.clone(),
            schema: stage.schema.clone(),
            model: cfg.model.clone(),
            max_turns: cfg.max_turns,
            budget_usd: cfg.budget_usd,
            add_dirs: vec![],
        };
        let position = (i + 1, method.stages.len());
        progress.step_started(&stage.schema_name, position);
        let since = Instant::now();
        let out = match llm.run(&request) {
            Ok(out) => out,
            Err(e) => {
                let spent = match &e {
                    RuntimeError::Protocol(m) => stopped_run(m).and_then(|run| run.cost.parse().ok()),
                    _ => None,
                };
                progress.step_ended(&stage.schema_name, position, since, false, spent);
                let finished = dir.as_ref().map(|(_, d)| d.as_path());
                let error = step_error(&stage.schema_name, position, cfg, finished, e);
                progress.failed_step = Some((stage.schema_name.clone(), error.code));
                return Err(error);
            }
        };
        progress.step_ended(&stage.schema_name, position, since, true, Some(out.cost_usd));
        cost += out.cost_usd;
        let (_, plan_dir) = match &dir {
            Some(d) => d,
            None => {
                let title = out.output.get("title").and_then(Value::as_str).unwrap_or("plan");
                let slug = slug.map(str::to_string).unwrap_or_else(|| slugify(title));
                let plan_dir: PathBuf = root.join(FACTORY_DIR).join("plan").join(&slug);
                std::fs::create_dir_all(&plan_dir)?;
                std::fs::write(plan_dir.join("idea.md"), idea)?;
                dir.insert((slug, plan_dir))
            }
        };
        let json_file = plan_dir.join(format!("{}.json", stage.schema_name));
        std::fs::write(&json_file, pretty(&out.output))?;
        let markdown = out.output.get("prd_markdown").and_then(Value::as_str);
        if let Some(md) = markdown {
            std::fs::write(plan_dir.join("prd.md"), md)?;
            questions = count_open_questions(md);
        }
        if prd_path.is_empty() || markdown.is_some() {
            let shown = if markdown.is_some() {
                plan_dir.join("prd.md")
            } else {
                json_file
            };
            prd_path = shown.to_string_lossy().replace('\\', "/");
        }
        input = markdown
            .map(str::to_string)
            .unwrap_or_else(|| pretty(&out.output));
        last = out.output;
    }
    let (slug, _) = dir.expect("active_prompts guarantees at least one prompt stage");
    Ok(Staged {
        slug,
        prd_path,
        questions,
        cost,
        last,
    })
}

fn new(
    cli: &Cli,
    from: &Path,
    dry_run: bool,
    no_epic: bool,
    slug: Option<&str>,
) -> Result<Rendered, AppError> {
    let idea = read_md(from)?;
    let ctx = Ctx::load(cli)?;
    let method = active_prompts(&ctx)?;
    let cfg = &ctx.config.planner;
    let llm = planner_from_config(&cfg.runner, &ctx.root)
        .map_err(|e| AppError::new(ErrorCode::Backend, e.to_string()))?;
    // the lock comes first: a stored start without it would read as a plan that was cut off
    let (plan, _lock) = serve_pulse::lock_plan(&ctx.root).map_err(AppError::io)?;
    let mut progress = Progress::new(&ctx.store, plan, dry_run, cli.quiet);
    progress.record(PlanEvent::Started {
        steps: method.stages.iter().map(|s| s.schema_name.clone()).collect(),
    });
    let outcome = plan_and_create(
        &ctx,
        llm.as_ref(),
        &method,
        &idea,
        dry_run,
        no_epic,
        slug,
        &mut progress,
    );
    progress.ended(&outcome, cfg);
    outcome.map(|done| done.rendered)
}

/// The part of `plan new` whose start and end the store holds.
#[allow(clippy::too_many_arguments)]
fn plan_and_create(
    ctx: &Ctx,
    llm: &dyn Structured,
    method: &ActivePrompts,
    idea: &str,
    dry_run: bool,
    no_epic: bool,
    slug: Option<&str>,
    progress: &mut Progress<'_>,
) -> Result<Planned, AppError> {
    let cfg = &ctx.config.planner;
    let Staged {
        slug,
        prd_path,
        questions,
        cost,
        last,
    } = run_stages(llm, &ctx.root, cfg, method, idea, slug, progress)?;
    let plan = tasks_from_value(&last)?;
    let warnings = warnings_of(&plan, Some(&ctx.root));
    if dry_run {
        return Ok(Planned {
            rendered: dry_run_view(&plan, warnings, Some((prd_path, questions)))?,
            epic: None,
            created: 0,
            skipped: 0,
        });
    }
    let mut res = create_from_plan(ctx, &plan, &format!("plan:{slug}"), no_epic)?;
    res.slug = Some(slug.clone());
    res.prd_path = Some(prd_path.clone());
    res.cost_usd = Some(cost);
    res.questions = Some(questions);
    res.warnings = warnings;
    let text = format!(
        "plan `{slug}`: PRD at {prd_path}; {} issue(s) created, {} skipped{}; llm cost ${cost:.3}{}{}",
        res.created.len(),
        res.skipped.len(),
        res.epic
            .as_ref()
            .map(|e| format!(", epic {e}"))
            .unwrap_or_default(),
        warning_notes(&res.warnings),
        questions_note(questions, &prd_path)
    );
    Ok(Planned {
        rendered: Rendered::new(&res, text)?,
        epic: res.epic.clone(),
        created: res.created.len(),
        skipped: res.skipped.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use klobuk_runtime::llm::{parse_result, FakeLlm, StructuredResult};
    use serde_json::json;

    /// The fake planner for the steps that succeed; the `failing` step ends the way `claude -p`
    /// ends on a limit: the real result object goes through `parse_result`, as in production.
    struct StopsAt {
        fake: FakeLlm,
        failing: &'static str,
        stdout: String,
    }

    impl Structured for StopsAt {
        fn run(&self, req: &StructuredRequest) -> Result<StructuredResult, RuntimeError> {
            if req.schema_name == self.failing {
                return parse_result(&self.stdout, "");
            }
            self.fake.run(req)
        }
    }

    fn claude_result(subtype: &str, cost: f64, turns: u32, errors: &[&str]) -> String {
        json!({
            "type": "result", "subtype": subtype, "is_error": true, "num_turns": turns,
            "total_cost_usd": cost, "session_id": "s-1", "errors": errors,
        })
        .to_string()
    }

    fn two_stages() -> ActivePrompts {
        let stage = |name: &str| super::super::method::PromptStage {
            prompt: "Language: {{language}}".into(),
            schema_name: name.into(),
            schema: json!({}),
        };
        ActivePrompts {
            language: "en".into(),
            stages: vec![stage("prd"), stage("issues")],
        }
    }

    /// Runs both stages in a fresh repo root; `failing` is the step that hits a limit.
    fn run_into(
        failing: &'static str,
        stdout: String,
        cfg: &PlannerCfg,
    ) -> (tempfile::TempDir, Result<Staged, AppError>) {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fake-llm.json");
        let canned = json!({ "responses": {
            "prd": { "title": "Greeting feature", "prd_markdown": "# Greeting feature\n" },
            "issues": { "tasks": [] },
        }});
        std::fs::write(&state, canned.to_string()).unwrap();
        let store = klobuk_store::SqliteStore::open(&root.path().join("factory.db")).unwrap();
        let mut progress = Progress::new(&store, "p".into(), false, true);
        let llm = StopsAt {
            fake: FakeLlm::new(&state),
            failing,
            stdout,
        };
        let res = run_stages(
            &llm,
            root.path(),
            cfg,
            &two_stages(),
            "an idea",
            None,
            &mut progress,
        );
        (root, res)
    }

    fn cfg(budget_usd: f64, max_turns: u32) -> PlannerCfg {
        PlannerCfg {
            budget_usd,
            max_turns,
            ..PlannerCfg::default()
        }
    }

    fn failure(res: Result<Staged, AppError>) -> AppError {
        match res {
            Err(e) => e,
            Ok(_) => panic!("the planner was expected to stop on a limit"),
        }
    }

    #[test]
    fn a_step_that_runs_out_of_budget_names_the_key_the_command_and_what_is_kept() {
        // the failure the owner met on 2026-11-28, with the budget the default was then
        let stdout = claude_result("error_max_budget_usd", 1.045, 1, &["Reached maximum budget ($1)"]);
        let (root, res) = run_into("issues", stdout, &cfg(1.0, 15));
        let e = failure(res);
        assert_eq!(e.code, ErrorCode::BudgetExceeded);
        assert_eq!(e.exit_code(), 1);
        let m = &e.message;
        for fact in [
            "`issues` (2 of 2)",
            "$1.045",
            "$1.00 per step",
            "`planner.budget_usd`",
            "`klobuk config set planner.budget_usd 2`",
            "no issues were created",
        ] {
            assert!(m.contains(fact), "missing `{fact}` in: {m}");
        }
        let dir = root.path().join(".factory/plan/greeting-feature");
        assert!(
            m.contains(&dir.to_string_lossy().replace('\\', "/")),
            "the plan directory is named: {m}"
        );
        assert!(dir.join("prd.md").exists(), "the finished step's artifacts stay");
        assert!(!dir.join("issues.json").exists(), "the stopped step wrote none");
        // what a script reads from the JSON envelope
        let env = serde_json::to_value(&e).unwrap();
        assert_eq!(env["code"], "budget_exceeded");
    }

    #[test]
    fn a_first_step_that_stops_leaves_nothing_behind_and_says_so() {
        let stdout = claude_result("error_max_budget_usd", 5.01, 3, &[]);
        let (root, res) = run_into("prd", stdout, &cfg(5.0, 15));
        let e = failure(res);
        assert_eq!(e.code, ErrorCode::BudgetExceeded);
        assert!(e.message.contains("`prd` (1 of 2)"), "{}", e.message);
        assert!(
            e.message.contains("klobuk config set planner.budget_usd 10`"),
            "{}",
            e.message
        );
        assert!(e.message.contains("nothing was written"), "{}", e.message);
        assert!(!root.path().join(".factory/plan").exists());
    }

    #[test]
    fn a_step_that_runs_out_of_turns_names_its_own_key_and_command() {
        let stdout = claude_result(
            "error_max_turns",
            0.42,
            15,
            &["Reached maximum number of turns (15)"],
        );
        let (_root, res) = run_into("prd", stdout, &cfg(5.0, 15));
        let e = failure(res);
        assert_eq!(e.code, ErrorCode::TurnsExceeded);
        let m = &e.message;
        for fact in [
            "`prd` (1 of 2)",
            "15 turn(s)",
            "$0.42",
            "`planner.max_turns`",
            "`klobuk config set planner.max_turns 30`",
        ] {
            assert!(m.contains(fact), "missing `{fact}` in: {m}");
        }
        assert!(!m.contains("budget"), "{m}");
    }

    #[test]
    fn a_step_that_never_yields_schema_valid_output_says_the_limit_is_fixed() {
        let stdout = claude_result("error_max_structured_output_retries", 0.9, 4, &[]);
        let (_root, res) = run_into("issues", stdout, &cfg(5.0, 15));
        let e = failure(res);
        assert_eq!(e.code, ErrorCode::OutputRetriesExceeded);
        assert!(
            e.message.contains("klobuk config set planner.model opus"),
            "{}",
            e.message
        );
        assert!(e.message.contains("is fixed"), "{}", e.message);
    }

    #[test]
    fn a_failure_that_is_not_a_limit_stays_a_backend_error_with_its_text() {
        let stdout = claude_result("error_during_execution", 0.0, 0, &["API Error: 529"]);
        let (_root, res) = run_into("prd", stdout, &cfg(5.0, 15));
        let e = failure(res);
        assert_eq!(e.code, ErrorCode::Backend);
        assert!(e.message.contains("error_during_execution"), "{}", e.message);
        assert!(e.message.contains("API Error: 529"), "{}", e.message);
    }

    #[test]
    fn the_raise_suggestion_never_proposes_zero() {
        let e = RuntimeError::Protocol(
            "claude run ended with error_max_budget_usd after 1 turn(s), $0.000: x".into(),
        );
        let err = step_error("prd", (1, 2), &cfg(0.0, 15), None, e);
        assert!(err.message.contains("planner.budget_usd 5`"), "{}", err.message);
    }
}
