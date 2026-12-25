use std::path::{Path, PathBuf};
use std::process::Command;

use klobuk_core::{RebaseOutcome, Vcs, VcsError};
use klobuk_vcs::GitCli;
use tempfile::TempDir;

#[track_caller]
fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(cwd).output().unwrap();
    // no arguments and no stderr: both can hold an identity or a path
    assert!(
        out.status.success(),
        "a git call failed (see the source location of this panic for which one)"
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Repo with one commit on `main` containing `a.txt` and `b.txt`.
fn repo() -> (TempDir, PathBuf) {
    let dir = tempfile::Builder::new().prefix("klobuk-vcs-").tempdir().unwrap();
    let root = dir.path().to_path_buf();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.email", "t@x"]);
    git(&root, &["config", "user.name", "t"]);
    git(&root, &["config", "core.autocrlf", "false"]);
    std::fs::write(root.join("a.txt"), "a\n").unwrap();
    std::fs::write(root.join("b.txt"), "b\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);
    (dir, root)
}

fn commit_file(dir: &Path, name: &str, content: &str, msg: &str) {
    std::fs::write(dir.join(name), content).unwrap();
    git(dir, &["add", name]);
    git(dir, &["commit", "-q", "-m", msg]);
}

#[test]
fn head_and_branch() {
    let (_d, root) = repo();
    let v = GitCli;
    assert_eq!(v.head(&root).unwrap().len(), 40);
    assert_eq!(v.current_branch(&root).unwrap(), "main");
    assert!(matches!(
        v.head(Path::new("C:/definitely/not/a/repo")).unwrap_err(),
        VcsError::Git(_) | VcsError::NotFound(_)
    ));
}

#[test]
fn worktree_add_creates_branch_from_base_and_returns_sha() {
    let (_d, root) = repo();
    let v = GitCli;
    let wt = root.join(".worktrees").join("asf-1");
    let base = v.worktree_add(&root, &wt, "feat/asf-1", "main").unwrap();
    assert_eq!(base, v.head(&root).unwrap());
    assert!(wt.join("a.txt").exists());
    assert_eq!(v.current_branch(&wt).unwrap(), "feat/asf-1");
    assert_eq!(
        v.current_branch(&root).unwrap(),
        "main",
        "main checkout untouched"
    );
    let wts = git(&root, &["worktree", "list", "--porcelain"]);
    assert!(wts.contains("feat/asf-1"));
}

#[test]
fn worktree_add_reuses_existing_branch_and_is_idempotent() {
    let (_d, root) = repo();
    let v = GitCli;
    git(&root, &["branch", "feat/asf-2", "main"]);
    let wt = root.join(".worktrees").join("asf-2");
    v.worktree_add(&root, &wt, "feat/asf-2", "main").unwrap();
    assert_eq!(v.current_branch(&wt).unwrap(), "feat/asf-2");
    // a second add on the same dir + branch is idempotent (restart after abort)
    let again = v.worktree_add(&root, &wt, "feat/asf-2", "main").unwrap();
    assert_eq!(again, v.head(&root).unwrap());
}

#[test]
fn worktree_remove_refuses_dirty_and_unmerged_then_succeeds() {
    let (_d, root) = repo();
    let v = GitCli;
    let wt = root.join(".worktrees").join("asf-3");
    v.worktree_add(&root, &wt, "feat/asf-3", "main").unwrap();
    std::fs::write(wt.join("c.txt"), "c\n").unwrap();
    let e = v.worktree_remove(&root, &wt).unwrap_err();
    assert!(
        matches!(e, VcsError::Dirty(ref f) if f.iter().any(|x| x.contains("c.txt"))),
        "{e}"
    );
    git(&wt, &["add", "c.txt"]);
    git(&wt, &["commit", "-q", "-m", "c"]);
    let e = v.worktree_remove(&root, &wt).unwrap_err();
    assert!(matches!(e, VcsError::Unmerged(_)), "{e}");
    git(&root, &["merge", "-q", "--ff-only", "feat/asf-3"]);
    v.worktree_remove(&root, &wt).unwrap();
    assert!(!wt.exists());
    assert!(
        git(&root, &["branch", "--list", "feat/asf-3"]).contains("feat/asf-3"),
        "branch kept"
    );
}

/// Simulates a rebase-merge: the lane's commits land on `main` under new SHAs (same patches).
fn rebase_merge_into_main(root: &Path, branch: &str, count: usize) {
    let range = format!("{branch}~{count}..{branch}");
    git(root, &["cherry-pick", &range]);
}

#[test]
fn worktree_remove_accepts_a_rebase_merged_branch() {
    let (_d, root) = repo();
    let v = GitCli;
    let wt = root.join(".worktrees").join("asf-10");
    v.worktree_add(&root, &wt, "feat/asf-10", "main").unwrap();
    commit_file(&wt, "c.txt", "c\n", "c");
    commit_file(&wt, "d.txt", "d\n", "d");
    // main moves on, then the lane is rebase-merged: same patches, different SHAs
    commit_file(&root, "b.txt", "b2\n", "main moves");
    rebase_merge_into_main(&root, "feat/asf-10", 2);
    let not_ancestor = Command::new("git")
        .args(["merge-base", "--is-ancestor", "feat/asf-10", "HEAD"])
        .current_dir(&root)
        .status()
        .unwrap();
    assert!(
        !not_ancestor.success(),
        "precondition: SHAs differ, so the ancestor check fails"
    );
    v.worktree_remove(&root, &wt).unwrap();
    assert!(!wt.exists());
    assert!(
        git(&root, &["branch", "--list", "feat/asf-10"]).contains("feat/asf-10"),
        "branch kept"
    );
}

#[test]
fn worktree_remove_refuses_a_branch_with_unique_commits_after_partial_rebase_merge() {
    let (_d, root) = repo();
    let v = GitCli;
    let wt = root.join(".worktrees").join("asf-11");
    v.worktree_add(&root, &wt, "feat/asf-11", "main").unwrap();
    commit_file(&wt, "c.txt", "c\n", "c");
    commit_file(&wt, "d.txt", "d\n", "d (never merged)");
    commit_file(&root, "b.txt", "b2\n", "main moves");
    // only the first lane commit reaches main
    git(&root, &["cherry-pick", "feat/asf-11~1"]);
    let e = v.worktree_remove(&root, &wt).unwrap_err();
    assert!(
        matches!(e, VcsError::Unmerged(ref b) if b == "feat/asf-11"),
        "{e}"
    );
    assert!(wt.exists(), "refused removal leaves the worktree");
}

#[test]
fn worktree_remove_refuses_a_branch_that_diverged_with_no_equivalent_commits() {
    let (_d, root) = repo();
    let v = GitCli;
    let wt = root.join(".worktrees").join("asf-12");
    v.worktree_add(&root, &wt, "feat/asf-12", "main").unwrap();
    commit_file(&wt, "c.txt", "c\n", "c");
    commit_file(&root, "b.txt", "b2\n", "main moves");
    let e = v.worktree_remove(&root, &wt).unwrap_err();
    assert!(matches!(e, VcsError::Unmerged(_)), "{e}");
}

#[test]
fn worktree_remove_keeps_removing_a_fresh_lane_via_the_ancestor_path() {
    // worker.rs rolls back a freshly created lane with worktree_remove; that must keep working.
    let (_d, root) = repo();
    let v = GitCli;
    let wt = root.join(".worktrees").join("asf-13");
    v.worktree_add(&root, &wt, "feat/asf-13", "main").unwrap();
    v.worktree_remove(&root, &wt).unwrap();
    assert!(!wt.exists());
}

#[test]
fn status_and_changed_files() {
    let (_d, root) = repo();
    let v = GitCli;
    let wt = root.join(".worktrees").join("asf-4");
    let base = v.worktree_add(&root, &wt, "feat/asf-4", "main").unwrap();
    assert!(v.status_porcelain(&wt).unwrap().is_empty());
    std::fs::create_dir_all(wt.join("src")).unwrap();
    commit_file(&wt, "src/x.rs", "x", "x");
    std::fs::write(wt.join("a.txt"), "changed\n").unwrap();
    assert_eq!(v.status_porcelain(&wt).unwrap().len(), 1, "uncommitted a.txt");
    let changed = v.changed_files(&wt, &base).unwrap();
    assert_eq!(
        changed,
        vec!["src/x.rs".to_string()],
        "committed only, forward slashes"
    );
    // main moved on: changed_files still measures against merge-base
    commit_file(&root, "b.txt", "b2\n", "main moves");
    assert_eq!(
        v.changed_files(&wt, "main").unwrap(),
        vec!["src/x.rs".to_string()]
    );
}

#[test]
fn rebase_clean_and_conflict() {
    let (_d, root) = repo();
    let v = GitCli;
    let wt = root.join(".worktrees").join("asf-5");
    v.worktree_add(&root, &wt, "feat/asf-5", "main").unwrap();
    commit_file(&wt, "c.txt", "c\n", "feature");
    commit_file(&root, "b.txt", "b2\n", "main moves");
    match v.rebase(&wt, "main").unwrap() {
        RebaseOutcome::Clean { head } => assert_eq!(head, v.head(&wt).unwrap()),
        other => panic!("{other:?}"),
    }
    assert_eq!(v.changed_files(&wt, "main").unwrap(), vec!["c.txt".to_string()]);

    // conflict: both sides edit a.txt
    commit_file(&wt, "a.txt", "feature\n", "feat a");
    commit_file(&root, "a.txt", "main\n", "main a");
    match v.rebase(&wt, "main").unwrap() {
        RebaseOutcome::Conflict { files } => assert_eq!(files, vec!["a.txt".to_string()]),
        other => panic!("{other:?}"),
    }
    assert!(
        v.status_porcelain(&wt).unwrap().is_empty(),
        "aborted rebase leaves a clean tree"
    );
    assert!(!wt.join(".git").is_dir() || !root.join(".git/worktrees/asf-5/rebase-merge").exists());
    assert_eq!(v.current_branch(&wt).unwrap(), "feat/asf-5");
}

#[test]
fn ff_merge_fast_forwards_and_refuses_non_ff_or_dirty() {
    let (_d, root) = repo();
    let v = GitCli;
    let wt = root.join(".worktrees").join("asf-6");
    v.worktree_add(&root, &wt, "feat/asf-6", "main").unwrap();
    commit_file(&wt, "c.txt", "c\n", "feature");
    let new_head = v.ff_merge(&root, "feat/asf-6").unwrap();
    assert_eq!(new_head, v.head(&wt).unwrap());
    assert!(root.join("c.txt").exists());

    // non-ff: main diverged
    commit_file(&wt, "d.txt", "d\n", "more");
    commit_file(&root, "e.txt", "e\n", "main moves");
    assert!(matches!(
        v.ff_merge(&root, "feat/asf-6").unwrap_err(),
        VcsError::Git(_)
    ));

    // dirty main refuses before touching anything
    std::fs::write(root.join("a.txt"), "dirty\n").unwrap();
    assert!(matches!(
        v.ff_merge(&root, "feat/asf-6").unwrap_err(),
        VcsError::Dirty(_)
    ));
}

/// The factory rewrites `.factory/issues.jsonl` (a committed file) on every status change; its
/// own state must never block integrating a branch.
#[test]
fn ff_merge_ignores_modified_factory_state_but_not_other_files() {
    let (_d, root) = repo();
    let v = GitCli;
    std::fs::create_dir_all(root.join(".factory")).unwrap();
    commit_file(&root, ".factory/issues.jsonl", "{\"kind\":\"meta\"}\n", "export");
    let wt = root.join(".worktrees").join("asf-7");
    v.worktree_add(&root, &wt, "feat/asf-7", "main").unwrap();
    commit_file(&wt, "f.txt", "f\n", "feature");
    std::fs::write(root.join(".factory/issues.jsonl"), "{\"kind\":\"issue\"}\n").unwrap();
    let head = v.ff_merge(&root, "feat/asf-7").unwrap();
    assert_eq!(head, v.head(&wt).unwrap());
    assert!(root.join("f.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join(".factory/issues.jsonl")).unwrap(),
        "{\"kind\":\"issue\"}\n",
        "the merge leaves the live export alone"
    );

    commit_file(&wt, "g.txt", "g\n", "more");
    std::fs::write(root.join("a.txt"), "dirty\n").unwrap();
    let e = v.ff_merge(&root, "feat/asf-7").unwrap_err();
    match e {
        VcsError::Dirty(files) => assert_eq!(files, vec![" M a.txt".to_string()], "{files:?}"),
        other => panic!("{other}"),
    }
}

/// A repo whose `main` tracks `.factory/config.toml`, with a branch worktree that changes `a.txt`,
/// `.factory/config.toml` and adds `new.txt`.
fn repo_with_branch(branch: &str) -> (TempDir, PathBuf, PathBuf) {
    let (d, root) = repo();
    std::fs::create_dir_all(root.join(".factory")).unwrap();
    commit_file(&root, ".factory/config.toml", "[a]\n", "config");
    let wt = root.join(".worktrees").join("wt");
    GitCli.worktree_add(&root, &wt, branch, "main").unwrap();
    commit_file(&wt, "a.txt", "branch\n", "a");
    commit_file(&wt, ".factory/config.toml", "[b]\n", "config");
    commit_file(&wt, "new.txt", "n\n", "new");
    (d, root, wt)
}

#[test]
fn dirty_overlap_names_only_the_tracked_dirty_files_the_branch_changes() {
    let (_d, root, _wt) = repo_with_branch("feat/asf-8");
    let v = GitCli;
    assert!(v.dirty_overlap(&root, "main", "feat/asf-8").unwrap().is_empty());

    std::fs::write(root.join("b.txt"), "dirty, the branch leaves it alone\n").unwrap();
    std::fs::write(root.join(".factory/config.toml"), "[local]\n").unwrap();
    std::fs::write(root.join("a.txt"), "staged\n").unwrap();
    git(&root, &["add", "a.txt"]);
    assert_eq!(
        v.dirty_overlap(&root, "main", "feat/asf-8").unwrap(),
        vec![".factory/config.toml".to_string(), "a.txt".to_string()],
        "unstaged and staged changes both count, b.txt does not"
    );
}

/// The incident of 2026-11-13: `ff_merge` ignores the factory's own files, so a dirty
/// `.factory/config.toml` slipped past its check and `git merge` refused with a plain git error.
#[test]
fn ff_merge_reports_a_dirty_factory_file_the_branch_changes_as_dirty() {
    let (_d, root, wt) = repo_with_branch("feat/asf-9");
    let v = GitCli;
    let before = v.head(&root).unwrap();
    std::fs::write(root.join(".factory/config.toml"), "[local]\n").unwrap();
    match v.ff_merge(&root, "feat/asf-9").unwrap_err() {
        VcsError::Dirty(files) => assert_eq!(files, vec![".factory/config.toml".to_string()]),
        other => panic!("{other}"),
    }
    assert_eq!(v.head(&root).unwrap(), before, "nothing was touched");

    git(&root, &["checkout", "--", ".factory/config.toml"]);
    assert_eq!(v.ff_merge(&root, "feat/asf-9").unwrap(), v.head(&wt).unwrap());
}

#[test]
fn ls_files_lists_tracked_with_forward_slashes() {
    let (_d, root) = repo();
    std::fs::create_dir_all(root.join("src")).unwrap();
    commit_file(&root, "src/m.rs", "", "m");
    let files = GitCli.ls_files(&root).unwrap();
    assert_eq!(
        files,
        vec!["a.txt".to_string(), "b.txt".to_string(), "src/m.rs".to_string()]
    );
}

#[test]
fn worktree_add_is_idempotent_for_an_existing_worktree_on_the_same_branch() {
    let (_d, root) = repo();
    let v = GitCli;
    let wt = root.join(".worktrees").join("asf-7");
    let base1 = v.worktree_add(&root, &wt, "feat/asf-7", "main").unwrap();
    commit_file(&wt, "c.txt", "c\n", "c");
    let base2 = v.worktree_add(&root, &wt, "feat/asf-7", "main").unwrap();
    assert_eq!(base1, base2, "same merge-base, nothing recreated");
    assert!(wt.join("c.txt").exists());
    // but a directory that is a worktree of another branch is refused
    let other = root.join(".worktrees").join("asf-8");
    v.worktree_add(&root, &other, "feat/asf-8", "main").unwrap();
    let e = v.worktree_add(&root, &other, "feat/asf-9", "main").unwrap_err();
    assert!(
        matches!(e, VcsError::Git(ref m) if m.contains("feat/asf-8")),
        "{e}"
    );
}

#[test]
fn added_commits_are_the_branchs_own_without_merges_and_what_they_bring_in() {
    let (_d, root) = repo();
    git(&root, &["checkout", "-q", "-b", "other"]);
    commit_file(&root, "other.txt", "o\n", "work of another branch");
    git(&root, &["checkout", "-q", "-b", "lane", "main"]);
    assert!(GitCli.added_commits(&root, "main").unwrap().is_empty());
    commit_file(
        &root,
        "c.txt",
        "c\n",
        "feat: ąść first\n\nbody line\n\nReviewed-by: Sam",
    );
    git(
        &root,
        &["merge", "-q", "--no-ff", "other", "-m", "Merge the other branch"],
    );
    commit_file(&root, "d.txt", "d\n", "second");
    git(&root, &["checkout", "-q", "main"]);
    commit_file(&root, "e.txt", "e\n", "main moves on");
    git(&root, &["checkout", "-q", "lane"]);

    let found = GitCli.added_commits(&root, "main").unwrap();
    let subjects: Vec<&str> = found.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, ["feat: ąść first", "second"]);
    assert_eq!(
        found[0].message.trim_end(),
        "feat: ąść first\n\nbody line\n\nReviewed-by: Sam"
    );
    assert!(git(&root, &["rev-parse", "HEAD"]).starts_with(&found[1].hash));
}

/// The way the file a sent-back worker reads says to reword commits: a marker for each, then one rebase.
#[test]
fn older_commits_and_the_newest_are_reworded_in_one_rebase_without_an_editor() {
    let (_d, root) = repo();
    git(&root, &["checkout", "-q", "-b", "lane"]);
    commit_file(&root, "c.txt", "c\n", "bad first");
    commit_file(&root, "d.txt", "d\n", "bad second");
    commit_file(&root, "f.txt", "f\n", "feat: keep me");
    // a merge after the commits to reword stays a merge
    git(&root, &["checkout", "-q", "-b", "other", "main"]);
    commit_file(&root, "other.txt", "o\n", "work of another branch");
    git(&root, &["checkout", "-q", "lane"]);
    git(
        &root,
        &["merge", "-q", "--no-ff", "other", "-m", "Merge the other branch"],
    );
    commit_file(&root, "g.txt", "g\n", "bad newest");
    let bad: Vec<String> = GitCli
        .added_commits(&root, "main")
        .unwrap()
        .into_iter()
        .filter(|c| c.subject.starts_with("bad"))
        .map(|c| c.hash)
        .collect();
    assert_eq!(bad.len(), 3);

    for (n, hash) in bad.iter().enumerate() {
        let marker = format!("amend! {hash}");
        let message = format!("feat: reworded {n}");
        git(
            &root,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "--only",
                "-m",
                &marker,
                "-m",
                &message,
            ],
        );
    }
    let before = format!("{}~1", bad[0]);
    git(
        &root,
        &[
            "-c",
            "sequence.editor=true",
            "rebase",
            "-q",
            "-i",
            "--autosquash",
            "--rebase-merges",
            &before,
        ],
    );

    assert_eq!(
        git(&root, &["rev-list", "--count", "--merges", "main..HEAD"]),
        "1"
    );
    let subjects: Vec<String> = GitCli
        .added_commits(&root, "main")
        .unwrap()
        .into_iter()
        .map(|c| c.subject)
        .collect();
    assert_eq!(
        subjects,
        [
            "feat: reworded 0",
            "feat: reworded 1",
            "feat: keep me",
            "feat: reworded 2"
        ]
    );
    for name in ["c.txt", "d.txt", "f.txt", "g.txt", "other.txt"] {
        assert!(root.join(name).exists(), "{name}");
    }
}

// ---- clean-up: long paths, directories in use, links ---------------------------------------------

/// A lane on `feat/<id>` that is merged (nothing ahead of `main`) and ignores `target/`.
fn merged_lane(root: &Path, id: &str) -> PathBuf {
    std::fs::write(root.join(".git").join("info").join("exclude"), "target/\n").unwrap();
    let wt = root.join(".worktrees").join(id);
    GitCli
        .worktree_add(root, &wt, &format!("feat/{id}"), "main")
        .unwrap();
    wt
}

/// A directory under `base` whose path is well past the 260 characters of Windows.
fn deep_dir(base: &Path) -> PathBuf {
    let mut dir = base.to_path_buf();
    for _ in 0..8 {
        dir = dir.join("a-rather-long-directory-name-0123456789");
    }
    assert!(dir.as_os_str().len() > 300);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn local_and_global_config(root: &Path) -> (Vec<u8>, String) {
    let local = std::fs::read(root.join(".git").join("config")).unwrap();
    let global = Command::new("git")
        .args(["config", "--global", "--list"])
        .current_dir(root)
        .output()
        .unwrap();
    (local, String::from_utf8_lossy(&global.stdout).into_owned())
}

#[test]
fn a_worktree_with_paths_past_260_characters_is_removed_whole_and_no_config_changes() {
    let (_d, root) = repo();
    let wt = merged_lane(&root, "asf-4");
    let deep = deep_dir(&wt.join("target"));
    std::fs::write(deep.join("out.bin"), "x").unwrap();
    let before = local_and_global_config(&root);
    GitCli.worktree_remove(&root, &wt).unwrap();
    assert!(!wt.exists(), "removed whole");
    assert!(local_and_global_config(&root) == before, "a git config changed");
}

#[test]
fn an_uncommitted_file_on_a_long_path_still_refuses_the_removal() {
    let (_d, root) = repo();
    let wt = merged_lane(&root, "asf-5");
    let file = deep_dir(&wt.join("notes")).join("draft.txt");
    std::fs::write(&file, "work").unwrap();
    let e = GitCli.worktree_remove(&root, &wt).unwrap_err();
    assert!(matches!(e, VcsError::Dirty(_)), "{}", e.code());
    assert!(file.exists());
}

#[test]
fn only_a_worktree_git_lists_counts_as_listed() {
    let (_d, root) = repo();
    let wt = merged_lane(&root, "asf-6");
    let stray = root.join(".worktrees").join("stray");
    std::fs::create_dir_all(&stray).unwrap();
    assert!(GitCli.worktree_listed(&root, &wt).unwrap());
    assert!(!GitCli.worktree_listed(&root, &stray).unwrap());
}

/// A directory link: a junction on Windows (no privilege needed), a symlink elsewhere.
fn link_dir(link: &Path, target: &Path) {
    #[cfg(windows)]
    {
        let out = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(out.status.success(), "mklink failed");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
}

fn outside_dir() -> TempDir {
    let outside = tempfile::Builder::new()
        .prefix("klobuk-outside-")
        .tempdir()
        .unwrap();
    std::fs::write(outside.path().join("keep.txt"), "keep").unwrap();
    outside
}

#[test]
fn a_link_inside_a_worktree_is_removed_as_a_link_by_both_removals() {
    let (_d, root) = repo();
    let outside = outside_dir();

    let wt = merged_lane(&root, "asf-7");
    std::fs::create_dir_all(wt.join("target")).unwrap();
    link_dir(&wt.join("target").join("link"), outside.path());
    GitCli.worktree_remove(&root, &wt).unwrap();
    assert!(!wt.exists());
    assert!(outside.path().join("keep.txt").exists(), "git followed the link");

    let left = root.join(".worktrees").join("asf-8");
    std::fs::create_dir_all(left.join("sub")).unwrap();
    link_dir(&left.join("sub").join("link"), outside.path());
    GitCli.remove_leftover(&root.join(".worktrees"), &left).unwrap();
    assert!(!left.exists());
    assert!(
        outside.path().join("keep.txt").exists(),
        "klobuk followed the link"
    );
}

#[test]
fn a_leftover_is_removed_only_as_a_plain_directory_right_under_the_worktrees_directory() {
    let (_d, root) = repo();
    let worktrees = root.join(".worktrees");
    std::fs::create_dir_all(worktrees.join("a").join("b")).unwrap();
    let outside = outside_dir();
    let refused = |p: &Path| GitCli.remove_leftover(&worktrees, p).is_err();

    assert!(refused(&worktrees), "the directory itself");
    assert!(refused(&worktrees.join("a").join("b")), "not a direct child");
    assert!(refused(&worktrees.join("..")), "upwards");
    assert!(refused(outside.path()), "somewhere else");

    let link = worktrees.join("link");
    link_dir(&link, outside.path());
    assert!(refused(&link), "a link is not a leftover");

    let clone = worktrees.join("clone");
    std::fs::create_dir_all(clone.join(".git")).unwrap();
    assert!(refused(&clone), "a repository of its own");

    let other = worktrees.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let gitdir = outside.path().to_string_lossy().replace('\\', "/");
    std::fs::write(other.join(".git"), format!("gitdir: {gitdir}\n")).unwrap();
    assert!(refused(&other), "a worktree some repository still knows");

    for kept in [&clone, &other, &worktrees.join("a").join("b")] {
        assert!(kept.exists());
    }
    assert!(outside.path().join("keep.txt").exists());
    assert!(root.join("a.txt").exists());
}

#[cfg(windows)]
#[test]
fn a_file_in_use_leaves_an_unlisted_directory_that_goes_once_it_is_let_go() {
    use std::os::windows::fs::OpenOptionsExt;

    let (_d, root) = repo();
    let wt = merged_lane(&root, "asf-9");
    std::fs::create_dir_all(wt.join("target")).unwrap();
    let held = wt.join("target").join("held.log");
    std::fs::write(&held, "x").unwrap();
    let handle = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&held)
        .unwrap();

    assert!(GitCli.worktree_remove(&root, &wt).is_err());
    assert!(wt.is_dir() && !GitCli.worktree_listed(&root, &wt).unwrap());
    let worktrees = root.join(".worktrees");
    assert!(GitCli.remove_leftover(&worktrees, &wt).is_err(), "still held");
    drop(handle);
    GitCli.remove_leftover(&worktrees, &wt).unwrap();
    assert!(!wt.exists());
}

#[test]
fn a_locked_worktree_is_refused_and_keeps_its_links() {
    let (_d, root) = repo();
    let outside = outside_dir();
    let wt = merged_lane(&root, "asf-10");
    std::fs::create_dir_all(wt.join("target")).unwrap();
    let link = wt.join("target").join("link");
    link_dir(&link, outside.path());
    git(&root, &["worktree", "lock", ".worktrees/asf-10"]);
    assert!(GitCli.worktree_remove(&root, &wt).is_err());
    assert!(link.join("keep.txt").exists(), "the link is still there");
}

#[test]
fn a_folder_git_does_not_list_is_refused_before_anything_in_it_is_touched() {
    let (_d, root) = repo();
    // a clean main checkout: git, asked inside the folder, answers for it and passes every check
    std::fs::write(root.join(".git").join("info").join("exclude"), ".worktrees/\n").unwrap();
    let outside = outside_dir();
    let stray = root.join(".worktrees").join("stray");
    std::fs::create_dir_all(&stray).unwrap();
    let link = stray.join("link");
    link_dir(&link, outside.path());
    assert!(GitCli.worktree_check(&root, &stray).is_err());
    assert!(GitCli.worktree_remove(&root, &stray).is_err());
    assert!(link.join("keep.txt").exists(), "the link is still there");
}

/// What `[[gate]] paths` is matched against: every kind of change, a move with both its paths.
#[test]
fn changed_files_names_changed_added_deleted_and_both_paths_of_a_moved_file() {
    let (_d, root) = repo();
    let v = GitCli;
    commit_file(&root, "c.txt", "c\nc\nc\n", "c");
    let wt = root.join(".worktrees").join("asf-6");
    v.worktree_add(&root, &wt, "feat/asf-6", "main").unwrap();
    commit_file(&wt, "a.txt", "changed\n", "change");
    commit_file(&wt, "added.txt", "new\n", "add");
    git(&wt, &["rm", "-q", "b.txt"]);
    git(&wt, &["mv", "c.txt", "moved.txt"]);
    git(&wt, &["commit", "-q", "-m", "delete and move"]);
    commit_file(&wt, "zażółć.txt", "z\n", "a name outside ASCII");
    assert_eq!(
        v.touched_files(&wt, "main").unwrap(),
        ["a.txt", "added.txt", "b.txt", "c.txt", "moved.txt", "zażółć.txt"]
    );
}
