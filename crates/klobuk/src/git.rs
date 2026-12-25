//! Thin git subprocess helpers (read-only in M1).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::output::AppError;

fn run(cwd: &Path, args: &[&str]) -> Result<String, AppError> {
    let out = klobuk_core::otel::withhold_keys(&mut Command::new("git"))
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| AppError::io(format!("cannot run git: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(AppError::not_found(format!(
            "git {} failed in {}: {stderr}",
            args.join(" "),
            cwd.display()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `git diff <base>...<branch>` piped into `git patch-id --verbatim`: a fingerprint of what the branch
/// changes relative to its merge-base with `base`, independent of commit SHAs, line offsets and of
/// where `base` has moved to. `None` when the branch changes nothing (`patch-id` prints no line).
///
/// The diff is passed on byte-for-byte (no trimming). `--verbatim` treats whitespace as significant,
/// so a whitespace-only edit yields a different id; it implies the stable algorithm (file order does
/// not matter) and needs git 2.39+, otherwise this errors and callers fall back to a normal review.
///
/// `git diff` follows the user's config: colour codes (`color.ui=always`) or an external diff
/// program (`diff.external`) leave `patch-id` nothing to read, hence `--no-color --no-ext-diff`.
pub fn patch_id(cwd: &Path, base: &str, branch: &str) -> Result<Option<String>, AppError> {
    let range = format!("{base}...{branch}");
    let diff = klobuk_core::otel::withhold_keys(&mut Command::new("git"))
        .args(["diff", "--no-color", "--no-ext-diff", &range])
        .current_dir(cwd)
        .output()
        .map_err(|e| AppError::io(format!("cannot run git: {e}")))?;
    if !diff.status.success() {
        return Err(AppError::not_found(format!(
            "git diff {range} failed in {}: {}",
            cwd.display(),
            String::from_utf8_lossy(&diff.stderr).trim()
        )));
    }
    let mut child = klobuk_core::otel::withhold_keys(&mut Command::new("git"))
        .args(["patch-id", "--verbatim"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| AppError::io(format!("cannot run git: {e}")))?;
    // feed stdin from a thread: a large diff must not deadlock against patch-id's full stdout pipe
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| AppError::io("git patch-id has no stdin".to_string()))?;
    let feeder = std::thread::spawn(move || stdin.write_all(&diff.stdout));
    let out = child
        .wait_with_output()
        .map_err(|e| AppError::io(format!("git patch-id failed: {e}")))?;
    // a broken pipe here means patch-id already stopped reading; its exit status tells the rest
    let _ = feeder.join();
    if !out.status.success() {
        return Err(AppError::not_found(format!(
            "git patch-id --verbatim failed for {range}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    // output is `<patch-id> <commit-id>`; for a bare diff the commit id is all zeros
    Ok(String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .map(str::to_string))
}

/// The shared `.git` directory (for a worktree: the main repository's `.git`).
pub fn common_dir(start: &Path) -> Result<PathBuf, AppError> {
    let s = run(
        start,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_err(|_| AppError::not_found(format!("{} is not inside a git repository", start.display())))?;
    Ok(PathBuf::from(s))
}

/// Repository root = parent of the common git dir. Works from the root, any subdirectory or a worktree.
pub fn locate_root(start: &Path) -> Result<PathBuf, AppError> {
    let common = common_dir(start)?;
    let root = common.parent().ok_or_else(|| {
        AppError::not_found(format!("cannot derive repository root from {}", common.display()))
    })?;
    Ok(root.to_path_buf())
}

/// A tracked file with an uncommitted change.
pub struct Change {
    pub path: String,
    /// `git add` has nothing to take under this name: the file was removed from the index (`git rm`,
    /// `git mv`, `git rm --cached`), or added and deleted again.
    pub gone: bool,
}

/// Tracked files of `root` with uncommitted changes, staged or not, sorted by path. Untracked and
/// ignored files are never listed. It runs in the background (the TUI refresh, the loop), so it must not
/// take `index.lock` from the owner's own git: `--no-optional-locks`.
pub fn uncommitted_tracked(root: &Path) -> Result<Vec<Change>, AppError> {
    let out = klobuk_core::otel::withhold_keys(&mut Command::new("git"))
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--no-renames",
            "--untracked-files=no",
        ])
        .current_dir(root)
        .output()
        .map_err(|e| AppError::io(format!("cannot run git: {e}")))?;
    if !out.status.success() {
        return Err(AppError::io(format!(
            "git status failed in {}: {}",
            root.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    // `XY path` per NUL-terminated entry; X may be a blank, so the output is not trimmed
    let mut changes: Vec<Change> = String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter_map(|entry| {
            let (state, path) = (entry.get(..2)?, entry.get(3..)?);
            (!path.is_empty()).then(|| Change {
                path: path.to_string(),
                gone: state.starts_with('D') || state == "AD",
            })
        })
        .collect();
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(changes)
}

/// Tracked files relative to the root, forward slashes (as `git ls-files` prints them).
pub fn tracked_files(root: &Path) -> Result<Vec<String>, AppError> {
    let s = run(root, &["ls-files", "-z"])?;
    Ok(s.split('\0')
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .collect())
}
