//! What `klobuk plan` can find wrong with a plan without a model.

use klobuk_core::plan::{check_plan, parse_md_tasks, DraftTask, ParsedPlan, PlanWarning, PlanWarningKind};

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn task(number: u32, scope: &[&str], new_files: &[&str], depends_on: &[u32]) -> DraftTask {
    DraftTask {
        number,
        title: format!("task {number}"),
        body: String::new(),
        file_scope: strings(scope),
        new_files: strings(new_files),
        acceptance: strings(&["cargo test passes"]),
        depends_on: depends_on.to_vec(),
        parallel: false,
        estimate: None,
    }
}

fn plan(tasks: Vec<DraftTask>) -> ParsedPlan {
    ParsedPlan {
        title: "Plan".into(),
        goal: None,
        tasks,
        ignored: Vec::new(),
    }
}

fn warning(kind: PlanWarningKind, tasks: &[u32], pattern: Option<&str>) -> PlanWarning {
    PlanWarning {
        kind,
        tasks: tasks.to_vec(),
        pattern: pattern.map(str::to_string),
    }
}

fn tracked() -> Vec<String> {
    strings(&["src/lib.rs", "src/menu.rs", "tests/menu.rs", "README.md"])
}

#[test]
fn a_plan_without_problems_gives_no_warning() {
    let p = plan(vec![
        task(1, &["src/lib.rs", "src/tea.rs"], &["src/tea.rs"], &[]),
        task(2, &["README.md", "tests/**"], &[], &[]),
        task(3, &["src/**"], &[], &[1]),
    ]);
    assert_eq!(check_plan(&p, Some(&tracked())), []);
}

#[test]
fn a_task_without_criteria_is_named() {
    let mut none = task(1, &["src/lib.rs"], &[], &[]);
    none.acceptance.clear();
    let mut blank = task(2, &["README.md"], &[], &[]);
    blank.acceptance = strings(&["  "]);
    let got = check_plan(&plan(vec![none, blank]), Some(&tracked()));
    assert_eq!(
        got,
        [
            warning(PlanWarningKind::NoCriteria, &[1], None),
            warning(PlanWarningKind::NoCriteria, &[2], None),
        ]
    );
    assert_eq!(got[0].to_string(), "task 1 has no acceptance criteria");
}

#[test]
fn a_pattern_that_matches_nothing_and_is_not_new_is_named() {
    let p = plan(vec![task(
        1,
        &["src/mneu.rs", "docs/**", "src/lib.rs", "docs/**"],
        &[],
        &[],
    )]);
    let got = check_plan(&p, Some(&tracked()));
    assert_eq!(
        got,
        [
            warning(PlanWarningKind::UnmatchedPattern, &[1], Some("src/mneu.rs")),
            warning(PlanWarningKind::UnmatchedPattern, &[1], Some("docs/**")),
        ],
        "a repeated pattern is named once"
    );
    assert_eq!(
        got[0].to_string(),
        "task 1: `src/mneu.rs` matches no tracked file and is not listed as new"
    );
}

#[test]
fn a_new_file_covers_the_patterns_that_reach_it_in_every_task() {
    let p = plan(vec![
        // listed as new: by its path, by a glob, and a path that reads as a glob itself
        task(
            1,
            &["docs/tea.md", "assets/**", "app/[id]/page.tsx"],
            &["docs/tea.md", "assets/cup.svg", "app/[id]/page.tsx"],
            &[],
        ),
        // changes what task 1 creates
        task(2, &["docs/**"], &[], &[1]),
    ]);
    assert_eq!(check_plan(&p, Some(&tracked())), []);
}

#[test]
fn shared_files_without_a_dependency_are_named() {
    let p = plan(vec![
        task(1, &["src/menu.rs"], &[], &[]),
        task(2, &["src/**"], &[], &[]),
        // a new file inside another task's glob
        task(3, &["docs/tea.md"], &["docs/tea.md"], &[]),
        task(4, &["docs/**"], &[], &[]),
    ]);
    let got = check_plan(&p, Some(&tracked()));
    assert_eq!(
        got,
        [
            warning(PlanWarningKind::SharedFiles, &[1, 2], None),
            warning(PlanWarningKind::SharedFiles, &[3, 4], None),
        ]
    );
    assert_eq!(
        got[0].to_string(),
        "tasks 1 and 2 share files and neither depends on the other"
    );
}

#[test]
fn a_dependency_through_another_task_orders_the_pair() {
    let p = plan(vec![
        task(1, &["src/menu.rs"], &[], &[]),
        task(2, &["README.md"], &[], &[1]),
        task(3, &["src/menu.rs"], &[], &[2]),
    ]);
    assert_eq!(check_plan(&p, Some(&tracked())), []);
    // and a cycle does not hang the walk
    let p = plan(vec![
        task(1, &["src/menu.rs"], &[], &[2]),
        task(2, &["README.md"], &[], &[1]),
        task(3, &["src/menu.rs"], &[], &[]),
    ]);
    assert_eq!(
        check_plan(&p, Some(&tracked())),
        [warning(PlanWarningKind::SharedFiles, &[1, 3], None)]
    );
}

#[test]
fn a_task_without_a_scope_names_no_shared_files() {
    let p = plan(vec![task(1, &[], &[], &[]), task(2, &["src/lib.rs"], &[], &[])]);
    assert_eq!(check_plan(&p, Some(&tracked())), []);
}

#[test]
fn without_a_file_list_only_the_patterns_are_left_unchecked() {
    let mut a = task(1, &["src/menu.rs"], &[], &[]);
    a.acceptance.clear();
    let got = check_plan(&plan(vec![a, task(2, &["src/menu.rs"], &[], &[])]), None);
    assert_eq!(
        got,
        [
            warning(PlanWarningKind::NoCriteria, &[1], None),
            warning(PlanWarningKind::SharedFiles, &[1, 2], None),
        ]
    );
}

#[test]
fn create_and_add_labels_name_new_files() {
    let md = "### Task 1: A
**Files:**
- Create: `src/tea.rs`
- **Add** docs/tea.md
- Modify: `src/lib.rs`
- Test: `tests/tea.rs`
- addons/cup.rs
- [ ] done
";
    let p = parse_md_tasks(md).unwrap();
    assert_eq!(p.tasks[0].new_files, ["src/tea.rs", "docs/tea.md"]);
    assert_eq!(p.tasks[0].file_scope.len(), 5);
}

#[test]
fn a_glob_listed_as_new_covers_the_paths_it_matches() {
    let p = plan(vec![
        task(1, &["crates/tea/**"], &["crates/tea/**"], &[]),
        task(2, &["crates/tea/src/lib.rs", "crates/tea/tests/**"], &[], &[1]),
    ]);
    assert_eq!(check_plan(&p, Some(&tracked())), []);
    // beside the new directory is not inside it
    let p = plan(vec![
        task(1, &["crates/tea/**"], &["crates/tea/**"], &[]),
        task(2, &["crates/cup/src/lib.rs"], &[], &[1]),
    ]);
    assert_eq!(
        check_plan(&p, Some(&tracked())),
        [warning(
            PlanWarningKind::UnmatchedPattern,
            &[2],
            Some("crates/cup/src/lib.rs")
        )]
    );
}

#[test]
fn a_new_glob_covers_a_path_that_reads_as_a_glob_itself() {
    let p = plan(vec![task(1, &["app/**", "app/[id]/page.tsx"], &["app/**"], &[])]);
    assert_eq!(check_plan(&p, Some(&tracked())), []);
}

#[test]
fn paths_under_a_new_glob_are_shared_with_the_task_that_creates_it() {
    let p = plan(vec![
        task(1, &["crates/tea/**"], &["crates/tea/**"], &[]),
        task(2, &["crates/tea/src/lib.rs"], &[], &[]),
        task(3, &["crates/tea/tests/**"], &[], &[]),
    ]);
    assert_eq!(
        check_plan(&p, Some(&tracked())),
        [
            warning(PlanWarningKind::SharedFiles, &[1, 2], None),
            warning(PlanWarningKind::SharedFiles, &[1, 3], None),
        ]
    );
}
