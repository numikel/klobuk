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
            banner.contains("will not be merged") && banner.contains("[1] Now"),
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
}
