mod common;

use common::Repo;
use klobuk_core::IssueStore;
use klobuk_store::SqliteStore;

const PLAN: &str = r#"# Greeting Feature Implementation Plan

**Goal:** Ship greet() with tests.

### Task 1: Scaffold module

**Files:**
- Create: `src/greet.rs`
- Modify: `src/lib.rs`

- [ ] **Step 1: failing test**
- [ ] **Step 2: implement**

### Task 2: Docs [parallel]

**Files:**
- Create: docs/greet.md

- [ ] write the doc page

### Task 3: Release notes

**Depends on:** Task 1, Task 2

- Files: `CHANGELOG.md`
- [ ] changelog entry
"#;

fn write_plan(repo: &Repo) -> String {
    let p = repo.path().join("plan.md");
    std::fs::write(&p, PLAN).unwrap();
    p.to_string_lossy().to_string()
}

#[test]
fn import_creates_epic_and_tasks_with_deps_and_scopes() {
    let r = Repo::initialised();
    let plan = write_plan(&r);
    let res = r.ok(&["plan", "import", &plan]);
    assert_eq!(res["epic"], "asf-1", "{res}");
    assert_eq!(res["created"].as_array().unwrap().len(), 3, "{res}");
    assert_eq!(res["skipped"].as_array().unwrap().len(), 0);
    let t1 = r.ok(&["issue", "show", "asf-2"]);
    assert_eq!(t1["issue"]["title"], "Scaffold module");
    assert_eq!(t1["issue"]["parent_id"], "asf-1");
    assert_eq!(
        t1["issue"]["file_scope"],
        serde_json::json!(["src/greet.rs", "src/lib.rs"])
    );
    assert_eq!(t1["issue"]["acceptance"][0]["text"], "failing test");
    assert_eq!(t1["issue"]["status"], "backlog");
    assert!(t1["issue"]["source"]
        .as_str()
        .unwrap()
        .ends_with("plan.md#task-1"));
    let t3 = r.ok(&["issue", "show", "asf-4"]);
    let deps: Vec<&str> = t3["deps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap())
        .collect();
    assert_eq!(deps, ["asf-2", "asf-3"]);
    let t2 = r.ok(&["issue", "show", "asf-3"]);
    assert!(
        t2["deps"].as_array().unwrap().is_empty(),
        "parallel task has no implicit dep"
    );
    let epic = r.ok(&["issue", "show", "asf-1"]);
    assert_eq!(epic["issue"]["type"], "epic");
    assert!(epic["issue"]["body"].as_str().unwrap().contains("Ship greet()"));
    // ready promotion makes the roots startable
    assert_eq!(r.ok(&["issue", "ready"]), serde_json::json!(["asf-2", "asf-3"]));
}

#[test]
fn import_dry_run_writes_nothing_and_reimport_skips_existing() {
    let r = Repo::initialised();
    let plan = write_plan(&r);
    let res = r.ok(&["plan", "import", &plan, "--dry-run"]);
    assert_eq!(res["dry_run"], true);
    assert_eq!(res["tasks"].as_array().unwrap().len(), 3, "{res}");
    assert!(res.get("ignored_checkboxes").is_none(), "{res}");
    assert_eq!(r.ok(&["issue", "list"]).as_array().unwrap().len(), 0);
    r.ok(&["plan", "import", &plan]);
    let again = r.ok(&["plan", "import", &plan]);
    assert_eq!(again["created"].as_array().unwrap().len(), 0, "{again}");
    assert_eq!(again["skipped"].as_array().unwrap().len(), 3);
    assert_eq!(
        r.ok(&["issue", "list"]).as_array().unwrap().len(),
        4,
        "epic + 3 tasks, no duplicates"
    );
}

#[test]
fn import_without_epic_and_bad_file() {
    let r = Repo::initialised();
    let plan = write_plan(&r);
    let res = r.ok(&["plan", "import", &plan, "--no-epic"]);
    assert!(res["epic"].is_null());
    assert_eq!(r.ok(&["issue", "show", "asf-1"])["issue"]["type"], "task");
    let (code, ecode, _) = r.err(&["plan", "import", "missing.md"]);
    assert_eq!((code, ecode.as_str()), (1, "io"));
    let empty = r.path().join("empty.md");
    std::fs::write(&empty, "# nothing here\n").unwrap();
    let (code, ecode, msg) = r.err(&["plan", "import", empty.to_str().unwrap()]);
    assert_eq!((code, ecode.as_str()), (1, "validation"));
    assert!(msg.contains("no tasks"), "{msg}");
}

/// Glob scopes, and a checklist after the last task that belongs to none.
const SECTIONED_PLAN: &str = r#"# Icon Set Plan

### Task 1: Copy the assets

**Files:**
- Create: `assets/**`
- Modify: **/*.css

- [ ] icons are copied

## Rollout

- [ ] announce it
- [ ] collect the feedback
"#;

#[test]
fn import_shows_glob_scopes_and_the_ignored_checkboxes() {
    let r = Repo::initialised();
    let file = r.path().join("icons.md");
    std::fs::write(&file, SECTIONED_PLAN).unwrap();
    let plan = file.to_str().unwrap();
    let note = "ignored 2 checkbox line(s) outside any task under `## Rollout`";
    let ignored = serde_json::json!([{ "heading": "## Rollout", "count": 2 }]);
    let printed = |args: &[&str]| {
        let out = r.klobuk().args(args).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let text = printed(&["plan", "import", plan, "--dry-run"]);
    assert!(text.contains(r#"scope ["assets/**", "**/*.css"]"#), "{text}");
    assert!(text.contains(note), "{text}");
    let res = r.ok(&["plan", "import", plan, "--dry-run"]);
    assert_eq!(
        res["tasks"][0]["file_scope"],
        serde_json::json!(["assets/**", "**/*.css"])
    );
    assert_eq!(
        res["tasks"][0]["acceptance"],
        serde_json::json!(["icons are copied"])
    );
    assert_eq!(res["ignored_checkboxes"], ignored);

    let text = printed(&["plan", "import", plan]);
    assert!(text.contains(note), "{text}");
    let again = r.ok(&["plan", "import", plan]);
    assert_eq!(again["ignored_checkboxes"], ignored);
}

fn fake_llm(repo: &Repo, responses: serde_json::Value) {
    std::fs::write(
        repo.path().join(".factory/fake-llm.json"),
        serde_json::json!({ "responses": responses }).to_string(),
    )
    .unwrap();
    let cfg = repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("runner = \"claude\"", "runner = \"fake\"");
    assert!(
        s.contains("runner = \"fake\""),
        "config template lacks [planner] runner"
    );
    std::fs::write(&cfg, s).unwrap();
}

fn canned() -> serde_json::Value {
    serde_json::json!({
        "prd": {
            "title": "Greeting feature",
            "summary": "Add greet() to the crate.",
            "goals": ["greet(name) returns Hello, <name>!"],
            "non_goals": ["i18n"],
            "constraints": ["no new dependencies"],
            "prd_markdown": "# Greeting feature

Add greet() to the crate.
"
        },
        "issues": {
            "epic": { "title": "Greeting feature", "body": "Add greet() to the crate." },
            "tasks": [
                { "number": 1, "title": "Implement greet", "body": "Add pub fn greet.", "file_scope": ["src/lib.rs"], "acceptance": ["greet(\"Ada\") == Hello, Ada!"], "depends_on": [], "estimate": "S" },
                { "number": 2, "title": "Document greet", "body": "README section.", "file_scope": ["README.md"], "acceptance": ["README mentions greet"], "depends_on": [1], "estimate": "S" }
            ]
        }
    })
}

#[test]
fn plan_new_runs_prd_then_issues_and_creates_them() {
    let r = Repo::initialised();
    fake_llm(&r, canned());
    let idea = r.path().join("idea.md");
    std::fs::write(
        &idea,
        "I want a greet function.
",
    )
    .unwrap();
    let res = r.ok(&["plan", "new", "--from", idea.to_str().unwrap()]);
    assert_eq!(res["slug"], "greeting-feature", "{res}");
    assert_eq!(res["epic"], "asf-1");
    assert_eq!(res["created"].as_array().unwrap().len(), 2);
    assert_eq!(res["cost_usd"], 0.0);
    let prd = std::fs::read_to_string(r.path().join(".factory/plan/greeting-feature/prd.md")).unwrap();
    assert!(prd.contains("# Greeting feature"));
    assert!(r
        .path()
        .join(".factory/plan/greeting-feature/issues.json")
        .exists());
    let t2 = r.ok(&["issue", "show", "asf-3"]);
    assert_eq!(t2["issue"]["title"], "Document greet");
    assert_eq!(t2["deps"][0]["id"], "asf-2");
    assert_eq!(t2["issue"]["estimate"], "S");
    assert_eq!(t2["issue"]["parent_id"], "asf-1");
    assert!(t2["issue"]["source"]
        .as_str()
        .unwrap()
        .starts_with("plan:greeting-feature#task-2"));
    // the fake recorded both calls with the idea on stdin of the first and the PRD on stdin of the second
    let log: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(r.path().join(".factory/fake-llm.json")).unwrap())
            .unwrap();
    let calls = log["log"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["schema_name"], "prd");
    assert!(calls[0]["stdin"]
        .as_str()
        .unwrap()
        .contains("I want a greet function."));
    assert_eq!(calls[1]["schema_name"], "issues");
    assert!(calls[1]["stdin"].as_str().unwrap().contains("# Greeting feature"));
}

#[test]
fn plan_new_dry_run_saves_artifacts_but_creates_no_issues_and_reports_llm_errors() {
    let r = Repo::initialised();
    fake_llm(&r, canned());
    let idea = r.path().join("idea.md");
    std::fs::write(
        &idea, "idea
",
    )
    .unwrap();
    let res = r.ok(&["plan", "new", "--from", idea.to_str().unwrap(), "--dry-run"]);
    assert_eq!(res["dry_run"], true);
    assert_eq!(res["tasks"].as_array().unwrap().len(), 2, "{res}");
    assert!(r.path().join(".factory/plan/greeting-feature/prd.md").exists());
    assert_eq!(r.ok(&["issue", "list"]).as_array().unwrap().len(), 0);

    // missing canned issues response → error names the step
    let mut only_prd = canned();
    only_prd.as_object_mut().unwrap().remove("issues");
    fake_llm(&r, only_prd);
    let (code, ecode, msg) = r.err(&["plan", "new", "--from", idea.to_str().unwrap()]);
    assert_eq!(code, 1);
    assert_eq!(ecode, "backend");
    assert!(msg.contains("issues"), "{msg}");
    let (code, _, _) = r.err(&["plan", "new", "--from", "nope.md"]);
    assert_eq!(code, 1);
}

/// Copies the shipped `klobuk-default` methodology into `.factory/methodologies/<name>/`, replaces its
/// first prompt with `prd_prompt` and makes it the active methodology.
fn local_methodology(repo: &Repo, name: &str, prd_prompt: &str) {
    let shipped = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("methodologies/klobuk-default");
    let dir = repo.path().join(".factory/methodologies").join(name);
    for rel in [
        "manifest.toml",
        "prompts/idea-to-prd.md",
        "prompts/prd-to-issues.md",
        "schemas/prd.json",
        "schemas/issues.json",
    ] {
        std::fs::create_dir_all(dir.join(rel).parent().unwrap()).unwrap();
        std::fs::copy(shipped.join(rel), dir.join(rel)).unwrap();
    }
    let manifest = std::fs::read_to_string(dir.join("manifest.toml"))
        .unwrap()
        .replace("name = \"klobuk-default\"", &format!("name = \"{name}\""));
    std::fs::write(dir.join("manifest.toml"), manifest).unwrap();
    std::fs::write(dir.join("prompts/idea-to-prd.md"), prd_prompt).unwrap();
    let cfg = repo.path().join(".factory/config.toml");
    let s = std::fs::read_to_string(&cfg)
        .unwrap()
        .replace("name = \"klobuk-default\"", &format!("name = \"{name}\""));
    assert!(
        s.contains(&format!("name = \"{name}\"")),
        "config template lacks [methodology] name"
    );
    std::fs::write(&cfg, s).unwrap();
}

fn planner_log(repo: &Repo) -> Vec<serde_json::Value> {
    let log: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(repo.path().join(".factory/fake-llm.json")).unwrap())
            .unwrap();
    log["log"].as_array().unwrap().clone()
}

#[test]
fn plan_new_sends_the_prompts_of_the_active_local_methodology() {
    let r = Repo::initialised();
    fake_llm(&r, canned());
    let custom = "CUSTOM PRD PROMPT: answer in haiku.\n";
    local_methodology(&r, "custom", custom);
    let idea = r.path().join("idea.md");
    std::fs::write(&idea, "I want a greet function.\n").unwrap();
    let res = r.ok(&["plan", "new", "--from", idea.to_str().unwrap()]);
    assert_eq!(res["created"].as_array().unwrap().len(), 2, "{res}");
    let calls = planner_log(&r);
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0]["instruction"], custom,
        "first stage must use the local prompt"
    );
    assert_eq!(calls[0]["schema_name"], "prd");
    let shipped_issues = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("methodologies/klobuk-default/prompts/prd-to-issues.md"),
    )
    .unwrap();
    assert_eq!(
        calls[1]["instruction"],
        shipped_issues.replace("{{language}}", "en").as_str()
    );
    assert_eq!(calls[1]["schema_name"], "issues");
}

fn shipped_prompt(name: &str) -> String {
    std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("methodologies/klobuk-default/prompts")
            .join(name),
    )
    .unwrap()
}

/// Rewrites `[methodology] language` of a local methodology; `None` removes the key.
fn set_language(repo: &Repo, name: &str, language: Option<&str>) {
    let path = repo
        .path()
        .join(".factory/methodologies")
        .join(name)
        .join("manifest.toml");
    let manifest = std::fs::read_to_string(&path).unwrap();
    let line = "language = \"en\"\n";
    assert!(manifest.contains(line), "manifest lacks the language key");
    let replacement = language
        .map(|l| format!("language = \"{l}\"\n"))
        .unwrap_or_default();
    std::fs::write(&path, manifest.replace(line, &replacement)).unwrap();
}

/// Runs `plan new` with the fake planner and returns the instructions of both planner calls.
fn instructions_of_plan_new(repo: &Repo) -> Vec<String> {
    let idea = repo.path().join("idea.md");
    std::fs::write(&idea, "I want a greet function.\n").unwrap();
    repo.ok(&["plan", "new", "--from", idea.to_str().unwrap()]);
    planner_log(repo)
        .iter()
        .map(|c| c["instruction"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn shipped_prompts_differ_from_their_rendering_only_by_the_language_line() {
    let r = Repo::initialised();
    fake_llm(&r, canned());
    let got = instructions_of_plan_new(&r);
    assert_eq!(got.len(), 2);
    for (instruction, file) in got.iter().zip(["idea-to-prd.md", "prd-to-issues.md"]) {
        let shipped = shipped_prompt(file);
        assert_eq!(
            shipped.matches("Language: {{language}}\n").count(),
            1,
            "{file} must carry exactly one language placeholder line"
        );
        assert!(instruction.contains("Language: en"), "{file}: {instruction}");
        assert!(!instruction.contains("{{language}}"), "{file}: {instruction}");
        assert_eq!(
            instruction,
            &shipped.replace("Language: {{language}}\n", "Language: en\n"),
            "{file}: the language line is the only difference"
        );
    }
}

#[test]
fn plan_new_renders_the_manifest_language_and_defaults_to_en() {
    for (language, expected) in [(Some("pl"), "Language: pl"), (None, "Language: en")] {
        let r = Repo::initialised();
        fake_llm(&r, canned());
        local_methodology(&r, "custom", &shipped_prompt("idea-to-prd.md"));
        set_language(&r, "custom", language);
        let got = instructions_of_plan_new(&r);
        assert_eq!(got.len(), 2);
        for instruction in &got {
            assert!(
                instruction.contains(expected),
                "{language:?}: expected `{expected}` in {instruction}"
            );
            assert!(!instruction.contains("{{language}}"), "{instruction}");
        }
    }
}

#[test]
fn plan_new_rejects_an_unknown_methodology_and_one_without_prompt_stages() {
    let r = Repo::initialised();
    fake_llm(&r, canned());
    let idea = r.path().join("idea.md");
    std::fs::write(&idea, "idea\n").unwrap();
    let cfg = r.path().join(".factory/config.toml");
    let base = std::fs::read_to_string(&cfg).unwrap();

    std::fs::write(&cfg, base.replace("name = \"klobuk-default\"", "name = \"nope\"")).unwrap();
    let (code, ecode, msg) = r.err(&["plan", "new", "--from", idea.to_str().unwrap()]);
    assert_eq!((code, ecode.as_str()), (1, "not_found"), "{msg}");
    assert!(msg.contains("nope"), "{msg}");

    std::fs::write(
        &cfg,
        base.replace("name = \"klobuk-default\"", "name = \"spec-kit\""),
    )
    .unwrap();
    let (code, ecode, msg) = r.err(&["plan", "new", "--from", idea.to_str().unwrap()]);
    assert_eq!((code, ecode.as_str()), (1, "validation"), "{msg}");
    assert!(msg.contains("prompt"), "{msg}");
    assert!(
        !r.path().join(".factory/plan").exists(),
        "nothing written on error"
    );
}

/// `canned()` with a PRD that leaves two questions open, one of them blocking.
fn canned_with_open_questions() -> serde_json::Value {
    let mut v = canned();
    v["prd"]["prd_markdown"] = "# Greeting feature

Greeting language [OPEN Q1].

## Open questions

### Q1: Which language does the greeting use?
Blocks: yes (US-01)

### Q2: Should the name be capitalised?
Blocks: no
"
    .into();
    v
}

/// The text `plan new` prints for `idea.md`, with `extra` arguments.
fn plan_new_text(repo: &Repo, extra: &[&str]) -> String {
    let idea = repo.path().join("idea.md");
    std::fs::write(&idea, "I want a greet function.\n").unwrap();
    let out = repo
        .klobuk()
        .args(["plan", "new", "--from", idea.to_str().unwrap()])
        .args(extra)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn plan_new_names_the_open_questions_and_asks_to_answer_the_blocking_ones() {
    for extra in [&["--dry-run"][..], &[]] {
        let r = Repo::initialised();
        fake_llm(&r, canned_with_open_questions());
        let text = plan_new_text(&r, extra);
        let prd = ".factory/plan/greeting-feature/prd.md";
        let note = text
            .lines()
            .find(|l| l.starts_with("note: "))
            .unwrap_or_else(|| panic!("{extra:?}: no note in {text}"));
        for fact in [
            "2 open question(s), 1 blocking",
            prd,
            "answer the blocking one(s) before you start the loop",
        ] {
            assert!(note.contains(fact), "{extra:?}: missing `{fact}` in: {note}");
        }

        let idea = r.path().join("idea.md");
        let mut args = vec!["plan", "new", "--from", idea.to_str().unwrap()];
        args.extend_from_slice(extra);
        let res = r.ok(&args);
        assert_eq!(res["open_questions"], 2, "{res}");
        assert_eq!(res["blocking_questions"], 1, "{res}");
    }
}

#[test]
fn plan_new_prints_no_note_for_a_prd_without_open_questions() {
    for extra in [&["--dry-run"][..], &[]] {
        let r = Repo::initialised();
        fake_llm(&r, canned());
        let text = plan_new_text(&r, extra);
        assert!(!text.contains("open question"), "{extra:?}: {text}");
        assert!(!text.contains("note:"), "{extra:?}: {text}");

        let idea = r.path().join("idea.md");
        let mut args = vec!["plan", "new", "--from", idea.to_str().unwrap()];
        args.extend_from_slice(extra);
        let res = r.ok(&args);
        assert_eq!(res["open_questions"], 0, "{res}");
        assert_eq!(res["blocking_questions"], 0, "{res}");
    }
}

#[test]
fn plan_new_does_not_ask_to_answer_when_no_open_question_blocks() {
    let r = Repo::initialised();
    let mut v = canned();
    v["prd"]["prd_markdown"] = "# P\n\n### Q1: Which colour?\nBlocks: no\n".into();
    fake_llm(&r, v);
    let text = plan_new_text(&r, &[]);
    assert!(text.contains("1 open question(s), 0 blocking"), "{text}");
    assert!(text.contains("before you start the loop"), "{text}");
    assert!(!text.contains("answer"), "{text}");
}

#[test]
fn the_shipped_prd_prompt_asks_for_the_marker_that_is_counted() {
    let prompt = shipped_prompt("idea-to-prd.md");
    for marker in ["`Blocks: yes`", "`Blocks: no`", "### Q1:"] {
        assert!(prompt.contains(marker), "the prompt does not ask for {marker}");
    }
}

/// One problem of each kind: task 1 has no criteria and names a file that is neither tracked nor new;
/// tasks 1 and 2 share a new file and neither depends on the other.
const FLAWED_PLAN: &str = r#"# Tea Plan

### Task 1: Brew

**Files:**
- Create: `src/brew.rs`
- Modify: `src/kettel.rs`

### Task 2: Serve [parallel]

**Files:**
- Modify: `src/brew.rs`

- [ ] the cup is served
"#;

fn flawed_warnings() -> serde_json::Value {
    serde_json::json!([
        { "kind": "no_criteria", "tasks": [1] },
        { "kind": "unmatched_pattern", "tasks": [1], "pattern": "src/kettel.rs" },
        { "kind": "shared_files", "tasks": [1, 2] },
    ])
}

const WARNING_LINES: [&str; 3] = [
    "warning: task 1 has no acceptance criteria",
    "warning: task 1: `src/kettel.rs` matches no tracked file and is not listed as new",
    "warning: tasks 1 and 2 share files and neither depends on the other",
];

fn warning_lines(text: &str) -> Vec<&str> {
    text.lines().filter(|l| l.starts_with("warning: ")).collect()
}

fn printed(mut klobuk: std::process::Command, args: &[&str]) -> String {
    let out = klobuk.args(args).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn import_warns_in_the_dry_run_and_still_creates_every_issue() {
    let r = Repo::initialised();
    let file = r.path().join("tea.md");
    std::fs::write(&file, FLAWED_PLAN).unwrap();
    let plan = file.to_str().unwrap();

    let text = printed(r.klobuk(), &["plan", "import", plan, "--dry-run"]);
    assert_eq!(warning_lines(&text), WARNING_LINES, "{text}");
    let dry = r.ok(&["plan", "import", plan, "--dry-run"]);
    assert_eq!(dry["warnings"], flawed_warnings(), "{dry}");
    assert_eq!(r.ok(&["issue", "list"]).as_array().unwrap().len(), 0);

    let res = r.ok(&["plan", "import", plan]);
    assert_eq!(res["warnings"], flawed_warnings(), "{res}");
    assert_eq!(res["created"].as_array().unwrap().len(), 2, "{res}");
    // the run that only skips says it again
    let text = printed(r.klobuk(), &["plan", "import", plan]);
    assert_eq!(warning_lines(&text), WARNING_LINES, "{text}");
}

#[test]
fn import_of_a_plan_without_problems_has_no_warning() {
    let r = Repo::initialised();
    let file = r.path().join("tea.md");
    let md = "### Task 1: Brew\n**Files:**\n- Create: `src/brew.rs`\n- Modify: `README.txt`\n- [ ] brewed\n";
    std::fs::write(&file, md).unwrap();
    let plan = file.to_str().unwrap();
    for args in [
        &["plan", "import", plan, "--dry-run"][..],
        &["plan", "import", plan],
    ] {
        let res = r.ok(args);
        assert!(res.get("warnings").is_none(), "{res}");
        let text = printed(r.klobuk(), args);
        assert!(warning_lines(&text).is_empty(), "{text}");
    }
}

#[test]
fn import_dry_run_outside_a_repository_leaves_the_patterns_unchecked() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("tea.md");
    std::fs::write(&file, FLAWED_PLAN).unwrap();
    let text = printed(
        common::klobuk_at(dir.path(), dir.path()),
        &["plan", "import", file.to_str().unwrap(), "--dry-run"],
    );
    assert_eq!(
        warning_lines(&text),
        [WARNING_LINES[0], WARNING_LINES[2]],
        "{text}"
    );
}

#[test]
fn plan_new_warns_from_the_planner_output_and_still_creates_the_issues() {
    let mut v = canned();
    v["issues"]["tasks"] = serde_json::json!([
        { "number": 1, "title": "Brew", "body": "", "file_scope": ["src/brew.rs", "src/kettel.rs"],
          "new_files": ["src/brew.rs"], "acceptance": [], "depends_on": [] },
        { "number": 2, "title": "Serve", "body": "", "file_scope": ["src/brew.rs"],
          "acceptance": ["the cup is served"], "depends_on": [] }
    ]);
    let r = Repo::initialised();
    fake_llm(&r, v);

    let text = plan_new_text(&r, &["--dry-run"]);
    assert_eq!(warning_lines(&text), WARNING_LINES, "{text}");
    let text = plan_new_text(&r, &[]);
    assert_eq!(warning_lines(&text), WARNING_LINES, "{text}");
    assert!(text.contains("2 issue(s) created"), "{text}");

    let idea = r.path().join("idea.md");
    let res = r.ok(&["plan", "new", "--from", idea.to_str().unwrap()]);
    assert_eq!(res["warnings"], flawed_warnings(), "{res}");
    assert_eq!(res["skipped"].as_array().unwrap().len(), 2, "{res}");
}

#[test]
fn the_shipped_prompts_name_no_outside_methodology_or_tool() {
    for file in ["idea-to-prd.md", "prd-to-issues.md"] {
        let prompt = shipped_prompt(file).to_ascii_lowercase();
        for name in [
            "superpowers",
            "spec-kit",
            "speckit",
            "bmad",
            "openspec",
            "taskmaster",
            "kiro",
            "10x",
        ] {
            assert!(!prompt.contains(name), "{file} names {name}");
        }
    }
}

#[test]
fn the_issues_stage_asks_for_the_new_files_it_has_a_field_for() {
    let schema = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("methodologies/klobuk-default/schemas/issues.json");
    let schema: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(schema).unwrap()).unwrap();
    assert_eq!(
        schema["properties"]["tasks"]["items"]["properties"]["new_files"]["type"],
        "array"
    );
    assert!(shipped_prompt("prd-to-issues.md").contains("`new_files`"));
}

/// The planning events of the store, oldest first: kind and payload.
fn plan_events(repo: &Repo) -> Vec<(String, serde_json::Value)> {
    let store = SqliteStore::open(&repo.path().join(".factory/factory.db")).unwrap();
    store
        .events_since(0, usize::MAX)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind.starts_with("plan."))
        .map(|e| (e.kind, e.payload))
        .collect()
}

/// An idea with a word nothing else in the repository holds.
fn secret_idea(repo: &Repo) -> String {
    let idea = repo.path().join("idea.md");
    std::fs::write(&idea, "Build the zebrafinch exporter.\n").unwrap();
    idea.to_str().unwrap().to_string()
}

fn assert_no_idea(repo: &Repo) {
    let store = SqliteStore::open(&repo.path().join(".factory/factory.db")).unwrap();
    for e in store.events_since(0, usize::MAX).unwrap() {
        let text = serde_json::to_string(&e).unwrap();
        assert!(!text.contains("zebrafinch"), "the idea is in {}", e.kind);
    }
}

#[test]
fn plan_new_stores_the_start_the_steps_and_the_epic_of_the_plan() {
    let r = Repo::initialised();
    fake_llm(&r, canned());
    let res = r.ok(&["plan", "new", "--from", &secret_idea(&r)]);
    let events = plan_events(&r);
    let kinds: Vec<&str> = events.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "plan.started",
            "plan.step_started",
            "plan.step_ended",
            "plan.step_started",
            "plan.step_ended",
            "plan.finished"
        ]
    );
    let plan = &events[0].1["plan"];
    assert!(events
        .iter()
        .all(|(_, p)| &p["plan"] == plan && p["dry_run"] == false));
    assert_eq!(events[0].1["steps"], 2);
    assert_eq!(events[0].1["names"], serde_json::json!(["prd", "issues"]));
    let end = &events[4].1;
    assert_eq!(
        (&end["step"], &end["number"], &end["of"], &end["ok"]),
        (
            &serde_json::json!("issues"),
            &serde_json::json!(2),
            &serde_json::json!(2),
            &serde_json::json!(true)
        )
    );
    assert!(end["seconds"].is_u64() && end["cost_usd"].is_f64(), "{end}");
    let finished = &events[5].1;
    assert_eq!(finished["epic"], res["epic"]);
    assert_eq!(finished["created"], 2);
    // the epic names its plan: the event belongs to it
    let store = SqliteStore::open(&r.path().join(".factory/factory.db")).unwrap();
    let last = store.events_since(0, usize::MAX).unwrap();
    let last = last.iter().rfind(|e| e.kind == "plan.finished").unwrap();
    assert_eq!(last.issue_id.as_ref().unwrap().as_str(), "asf-1");
    assert_no_idea(&r);
    assert!(
        std::fs::read_dir(r.path().join(".factory/runs"))
            .unwrap()
            .all(|f| !f.unwrap().file_name().to_string_lossy().starts_with("plan-")),
        "a plan that ended leaves no lock file"
    );
}

#[test]
fn plan_new_dry_run_is_marked_in_its_events() {
    let r = Repo::initialised();
    fake_llm(&r, canned());
    r.ok(&["plan", "new", "--from", &secret_idea(&r), "--dry-run"]);
    let events = plan_events(&r);
    assert_eq!(events.len(), 6);
    assert!(events.iter().all(|(_, p)| p["dry_run"] == true));
    assert!(events[5].1["epic"].is_null());
    assert_eq!(events[5].1["created"], 0);
    assert_no_idea(&r);
}

#[test]
fn a_failed_plan_stores_the_reason_and_a_command_and_not_what_the_planner_said() {
    let r = Repo::initialised();
    let mut only_prd = canned();
    only_prd.as_object_mut().unwrap().remove("issues");
    fake_llm(&r, only_prd);
    r.err(&["plan", "new", "--from", &secret_idea(&r)]);
    let events = plan_events(&r);
    let kinds: Vec<&str> = events.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        kinds[3..],
        ["plan.step_started", "plan.step_ended", "plan.failed"]
    );
    assert_eq!(events[4].1["ok"], false);
    let failed = &events[5].1;
    assert_eq!(failed["code"], "backend");
    assert_eq!(failed["reason"], "step `issues` failed in the planner");
    assert_eq!(failed["command"], "klobuk doctor");
    assert_no_idea(&r);

    // a task list the planner got wrong fails after the steps
    let mut bad = canned();
    bad["issues"]["tasks"][0]["depends_on"] = serde_json::json!([9]);
    fake_llm(&r, bad);
    r.err(&["plan", "new", "--from", &secret_idea(&r)]);
    let events = plan_events(&r);
    let (kind, failed) = events.last().unwrap();
    assert_eq!(kind, "plan.failed");
    assert_eq!(failed["code"], "validation");
    assert_eq!(failed["reason"], "the task list of the planner cannot be used");
    assert_eq!(failed["command"], "klobuk plan new --from <idea file>");
    assert_no_idea(&r);
}

#[test]
fn progress_goes_to_stderr_and_stdout_is_as_before() {
    let r = Repo::initialised();
    fake_llm(&r, canned());
    let idea = secret_idea(&r);
    let run = |extra: &[&str]| {
        let out = r
            .klobuk()
            .args(["plan", "new", "--from", &idea, "--dry-run"])
            .args(extra)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        (
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    let (stdout, stderr) = run(&[]);
    for line in [
        "plan: step 1/2 `prd` started",
        "plan: step 1/2 `prd` done in 0 s, $0.000",
        "plan: step 2/2 `issues` started",
        "plan: step 2/2 `issues` done in 0 s, $0.000",
    ] {
        assert!(stderr.contains(line), "missing `{line}` in: {stderr}");
    }
    assert!(!stdout.contains("plan: step"), "{stdout}");
    assert!(stdout.starts_with("Greeting feature\n"), "{stdout}");
    let (json, stderr) = run(&["--json"]);
    assert_eq!(json.lines().count(), 1, "{json}");
    assert!(json.starts_with("{\"ok\":true"), "{json}");
    assert!(stderr.contains("plan: step 1/2"), "{stderr}");
    for extra in [&["--quiet"][..], &["--quiet", "--json"][..]] {
        let (stdout, stderr) = run(extra);
        assert!(!stderr.contains("plan: step"), "{stderr}");
        assert_eq!(stdout.is_empty(), !extra.contains(&"--json"), "{stdout}");
    }
}

#[test]
fn the_steps_of_a_plan_are_those_of_the_methodology() {
    let r = Repo::initialised();
    let mut three = canned();
    three["review"] = serde_json::json!({ "note": "fine" });
    fake_llm(&r, three);
    local_methodology(&r, "three", "PRD please.\n");
    let manifest = r.path().join(".factory/methodologies/three/manifest.toml");
    let s = std::fs::read_to_string(&manifest).unwrap().replace("\r\n", "\n");
    let middle = "[[stage]]\nid = \"prd-review\"\ntitle = \"Review\"\nkind = \"prompt\"\n\
                  prompt = \"prompts/idea-to-prd.md\"\nschema = \"schemas/review.json\"\n\n\
                  [[stage]]\nid = \"prd-to-issues\"";
    let s = s.replace("[[stage]]\nid = \"prd-to-issues\"", middle);
    std::fs::write(&manifest, s).unwrap();
    std::fs::write(
        manifest.with_file_name("schemas").join("review.json"),
        "{\"type\":\"object\"}",
    )
    .unwrap();
    r.ok(&["plan", "new", "--from", &secret_idea(&r), "--dry-run"]);
    let events = plan_events(&r);
    assert_eq!(
        events[0].1["names"],
        serde_json::json!(["prd", "review", "issues"])
    );
    assert_eq!(events.len(), 8);
    assert_eq!(
        (&events[5].1["number"], &events[5].1["of"]),
        (&serde_json::json!(3), &serde_json::json!(3))
    );
}
