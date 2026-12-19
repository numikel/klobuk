//! Uncommitted tracked files of the main checkout: what the loader reads, and where the TUI says it
//! (the Now view, the banner of the other views, the Config view).

use std::path::Path;
use std::process::Command;

use super::*;
use crate::commands::repo::Uncommitted;
use crate::ctx::Ctx;
use crate::tui::snapshot::{load_snapshot, RuntimeState};

const CONFIG_PATH: &str = ".factory/config.toml";
const ADD: &str = "git add .factory/config.toml";

fn dirty(mut s: Snapshot, file: &str) -> Snapshot {
    s.uncommitted = Uncommitted::new(vec![file.to_string()]);
    s
}

fn screen(view: View, mut s: Snapshot, width: u16, height: u16) -> String {
    s.derive();
    let mut a = App::new(s);
    a.view = view;
    render_to_text(&a, width, height)
}

/// A desk with one task in `status` and, for `running`, its active run.
fn busy(status: Status, running: bool) -> Snapshot {
    let mut s = desk(vec![issue("asf-1", "Title of asf-1", status)]);
    if running {
        s.runs.push(run("asf-1", RunState::Working, 0.1));
    }
    s
}

#[test]
fn now_lists_the_uncommitted_config_under_needs_you_while_work_runs_or_waits() {
    let queued = busy(Status::Ready, false);
    let mut in_queue = desk(live(&["asf-1"]));
    in_queue
        .queue
        .push(merge_item(1, "asf-1", MergeState::Queued, None, NOW));
    for (what, s) in [
        ("running", busy(Status::InProgress, true)),
        ("ready", queued),
        ("in the merge queue", in_queue),
    ] {
        let t = screen(View::Now, dirty(s, CONFIG_PATH), 120, 30);
        for part in [
            "NEEDS YOU (1)",
            CONFIG_PATH,
            "will not be merged",
            ADD,
            "git commit -m \"chore: commit local changes\" -- .factory/config.toml",
        ] {
            assert!(t.contains(part), "{what}: {part:?} missing:\n{t}");
        }
        assert!(!t.contains("Nothing needs you"), "{what}:\n{t}");
        assert!(!t.contains("&&"), "{what}:\n{t}");
    }
}

#[test]
fn now_keeps_the_warning_outside_needs_you_while_nothing_runs() {
    let t = screen(View::Now, dirty(desk(vec![]), CONFIG_PATH), 120, 30);
    assert!(t.contains("NEEDS YOU (0)"), "{t}");
    assert!(t.contains(CONFIG_PATH) && t.contains(ADD), "{t}");
}

#[test]
fn a_clean_checkout_shows_nothing_about_it() {
    for view in View::ALL {
        let t = screen(view, busy(Status::InProgress, true), 120, 30);
        assert!(
            !t.contains("uncommitted") && !t.contains("git add"),
            "{view:?}:\n{t}"
        );
    }
}

#[test]
fn every_view_but_now_has_a_banner_while_a_file_stays_uncommitted() {
    for view in View::ALL.into_iter().filter(|v| *v != View::Now) {
        let t = screen(view, dirty(desk(vec![]), "src/lib.rs"), 100, 30);
        let banner = t
            .lines()
            .find(|l| l.contains("uncommitted: src/lib.rs"))
            .unwrap_or_else(|| panic!("{view:?}: no banner:\n{t}"));
        assert!(
            banner.contains("no branch will be merged") && banner.contains("[1] Now"),
            "{view:?}: {banner:?}"
        );
    }
}

#[test]
fn the_banner_stays_next_to_the_one_about_what_needs_you() {
    let mut s = busy(Status::InProgress, false);
    s.questions
        .push(comment("asf-1", CommentType::Question, "Which crate?"));
    let t = screen(View::Board, dirty(s, CONFIG_PATH), 100, 30);
    assert!(t.contains("asf-1 asks: Which crate?"), "{t}");
    assert!(t.contains("uncommitted: .factory/config.toml"), "{t}");
}

#[test]
fn the_config_view_says_to_commit_the_config_file_it_saved() {
    let t = screen(View::Config, dirty(desk(vec![]), CONFIG_PATH), 120, 30);
    for part in [
        "will not be merged",
        ADD,
        "git commit -m \"chore: commit local changes\" -- .factory/config.toml",
    ] {
        assert!(t.contains(part), "{part:?} missing:\n{t}");
    }
    let other = screen(View::Config, dirty(desk(vec![]), "src/lib.rs"), 120, 30);
    assert!(!other.contains("git add"), "only about the config file:\n{other}");
}

#[test]
fn the_config_view_keeps_the_selected_row_visible_beside_the_hint_in_a_small_terminal() {
    let mut s = dirty(desk(vec![]), CONFIG_PATH);
    s.derive();
    let mut a = App::new(s);
    a.view = View::Config;
    a.handle_key(key('G'));
    let t = render_to_text(&a, MIN_WIDTH, MIN_HEIGHT);
    assert!(t.contains('▸'), "{t}");
}

fn git(cwd: &Path, args: &[&str]) {
    let st = Command::new("git").args(args).current_dir(cwd).status().unwrap();
    assert!(st.success(), "git failed");
}

#[test]
fn the_loader_reads_the_uncommitted_files_of_the_main_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(root.join(".factory")).unwrap();
    std::fs::write(root.join(CONFIG_PATH), Config::default_toml()).unwrap();
    git(root, &["add", "."]);
    git(
        root,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let store = klobuk_store::SqliteStore::open_in_memory().unwrap();
    store.init_repo("D:/repo", "asf", "main").unwrap();
    let ctx = Ctx {
        root: root.to_path_buf(),
        config: Config::from_toml(Config::default_toml()).unwrap(),
        store,
        lane: LANE_HUMAN.into(),
        limits_file: None,
    };
    let load = || load_snapshot(&ctx, None, &BTreeMap::new(), &RuntimeState::default()).unwrap();
    assert_eq!(load().uncommitted, None);

    let edited = format!("{}\n# edited\n", Config::default_toml());
    std::fs::write(root.join(CONFIG_PATH), edited).unwrap();
    assert_eq!(
        load().uncommitted,
        Uncommitted::new(vec![CONFIG_PATH.to_string()])
    );

    let github = Config::default_toml().replace("target = \"local\"", "target = \"github\"");
    assert_ne!(github, Config::default_toml());
    std::fs::write(root.join(CONFIG_PATH), github).unwrap();
    assert!(load().uncommitted.is_some(), "the github target pulls main");
}

#[test]
fn now_names_the_active_task_whose_scope_holds_an_uncommitted_file() {
    let running = busy(Status::InProgress, true);
    let mut queued = desk(live(&["asf-1"]));
    queued
        .queue
        .push(merge_item(1, "asf-1", MergeState::Queued, None, NOW));
    for (what, s) in [("running", running), ("in the merge queue", queued)] {
        // the scope of the fixtures is `src/**`
        let t = screen(View::Now, dirty(s.clone(), "src/lib.rs"), 120, 30);
        assert!(
            t.contains("asf-1: its file scope holds the uncommitted src/lib.rs"),
            "{what}:\n{t}"
        );
        let other = screen(View::Now, dirty(s, CONFIG_PATH), 120, 30);
        assert!(!other.contains("its file scope"), "{what}:\n{other}");
    }
}

#[test]
fn now_keeps_the_other_sections_on_screen_with_many_uncommitted_files() {
    let files: Vec<String> = (0..25)
        .map(|i| format!("src/module_{i:02}/a_long_file_name.rs"))
        .collect();
    let with_files = |mut s: Snapshot| {
        s.uncommitted = Uncommitted::new(files.clone());
        s
    };
    let five = ["asf-1", "asf-2", "asf-3", "asf-4", "asf-5"];
    let mut many_tasks = desk(live(&five));
    for i in five {
        many_tasks.runs.push(run(i, RunState::Working, 0.1));
    }
    for (what, s, width, height) in [
        ("idle", desk(vec![]), 120, 30),
        ("one run", busy(Status::InProgress, true), 120, 30),
        (
            "one run, smallest",
            busy(Status::InProgress, true),
            MIN_WIDTH,
            MIN_HEIGHT,
        ),
        ("five runs", many_tasks, 120, 30),
    ] {
        let t = screen(View::Now, with_files(s), width, height);
        for part in [
            "uncommitted: 25 files:",
            "git add -u",
            "git commit -m \"chore: commit local changes\"",
            "RUNNING (",
            "UP NEXT",
            "DONE TODAY",
        ] {
            assert!(t.contains(part), "{what}: {part:?} missing:\n{t}");
        }
        assert!(!t.contains("module_10"), "{what}:\n{t}");
        if what == "five runs" {
            assert!(t.contains("+2 more tasks"), "{t}");
        }
    }
}

#[test]
fn now_and_the_banner_say_how_much_the_file_blocks() {
    for (file, said, other) in [
        (CONFIG_PATH, "branch changing it will not", "no branch"),
        ("src/lib.rs", "no branch will be merged", "branch changing"),
    ] {
        let banner = screen(View::Board, dirty(desk(vec![]), file), 120, 30);
        assert!(
            banner.contains(said) && !banner.contains(other),
            "{file}:\n{banner}"
        );
    }
    for (file, said, other) in [
        (
            CONFIG_PATH,
            "a branch that changes it will not be merged",
            "no branch",
        ),
        (
            "src/lib.rs",
            "no branch will be merged until it is committed",
            "a branch that changes",
        ),
    ] {
        let t = screen(View::Now, dirty(desk(vec![]), file), 120, 30);
        assert!(t.contains(said) && !t.contains(other), "{file}:\n{t}");
        // the narrow terminal keeps the meaning in the banner
        let narrow = screen(View::Board, dirty(desk(vec![]), file), MIN_WIDTH, 30);
        assert!(narrow.contains("will"), "{file}:\n{narrow}");
    }
}

/// A command is copied from the screen: a wrapped one would commit something else.
#[test]
fn now_never_breaks_a_command_across_two_lines() {
    let long = |i: usize| format!("src/module_{i}/a_rather_long_name.rs");
    let add = "git add -u";
    let commit = "git commit -m \"chore: commit local changes\"";
    for (files, width) in [
        (vec![long(1), long(2)], 120),
        (vec![long(1)], MIN_WIDTH),
        (vec![long(1), long(2), long(3)], 100),
    ] {
        let mut s = busy(Status::InProgress, true);
        s.uncommitted = Uncommitted::new(files.clone());
        let t = screen(View::Now, s, width, 30);
        let commands: Vec<&str> = t
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("git "))
            .collect();
        assert_eq!(commands, [add, commit], "{width} columns, {files:?}:\n{t}");
    }
    // where the command with the name fits, it names the file
    let mut s = busy(Status::InProgress, true);
    s.uncommitted = Uncommitted::new(vec![long(1)]);
    let t = screen(View::Now, s, 120, 30);
    let named = format!("{commit} -- {}", long(1));
    assert!(t.lines().any(|l| l.trim() == named), "{t}");
}

#[test]
fn a_github_target_says_a_factory_file_stops_the_pull_of_main() {
    let on_github = |mut s: Snapshot| {
        s.uncommitted = dirty(Snapshot::default(), CONFIG_PATH)
            .uncommitted
            .map(Uncommitted::on_github);
        s
    };
    let mut task = busy(Status::InProgress, true);
    task.issues[0].file_scope = vec![".factory/**".into()];
    for (view, s, said) in [
        (
            View::Now,
            task,
            "asf-1: its file scope holds the uncommitted .factory/config.toml; the main checkout cannot",
        ),
        (
            View::Now,
            desk(vec![]),
            "main cannot pull a merged branch that changes it",
        ),
        (
            View::Board,
            desk(vec![]),
            "main cannot pull a branch that changes it",
        ),
        (
            View::Config,
            desk(vec![]),
            "main cannot pull a merged branch that changes config.toml",
        ),
    ] {
        let t = screen(view, on_github(s), 120, 30);
        assert!(t.contains(said), "{view:?}: {said:?} missing:\n{t}");
        assert!(!t.contains("will not be merged"), "{view:?}:\n{t}");
    }
}
