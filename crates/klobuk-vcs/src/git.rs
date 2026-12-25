//! `GitCli`: shells out to `git`. Every operation is explicit and non-destructive by default:
//! no `--force`, no branch deletion, rebase conflicts are aborted and reported.

use std::path::{Component, Path};
use std::process::Command;

use klobuk_core::commits::Commit;
use klobuk_core::{RebaseOutcome, Vcs, VcsError};

pub struct GitCli;

/// Lets Git for Windows handle paths past 260 characters, for the one call it is passed to (and the
/// git processes that call starts). No config file is changed; other systems ignore it.
const LONG_PATHS: [&str; 2] = ["-c", "core.longpaths=true"];

fn run(dir: &Path, args: &[&str]) -> Result<String, VcsError> {
    if !dir.is_dir() {
        return Err(VcsError::NotFound(format!(
            "{} is not a directory",
            dir.display()
        )));
    }
    let out = klobuk_core::otel::withhold_keys(&mut Command::new("git"))
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|e| VcsError::Io(format!("cannot run git: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Err(VcsError::Git(format!(
            "git {} (in {}): {}",
            args.join(" "),
            dir.display(),
            if stderr.is_empty() { stdout } else { stderr }
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

fn lines(s: &str) -> Vec<String> {
    s.lines()
        .map(|l| l.trim_end().replace('\\', "/"))
        .filter(|l| !l.is_empty())
        .collect()
}

/// Modified or staged tracked files that block integrating into `dir`, ignoring the factory's own
/// state under `.factory/` (the issue export changes with every status update).
fn blocking_dirty(dir: &Path) -> Result<Vec<String>, VcsError> {
    Ok(
        lines(&run(dir, &["status", "--porcelain", "--untracked-files=no"])?)
            .into_iter()
            .filter(|l| !l.get(3..).unwrap_or("").starts_with(".factory/"))
            .collect(),
    )
}

/// Sorted paths `git diff` reports for `range` (a tree-ish or `a...b`; no renames, so both sides of a
/// rename are listed). NUL-separated, so a path is never quoted or split.
fn changed_paths(dir: &Path, range: &[&str]) -> Result<Vec<String>, VcsError> {
    let mut args = vec!["diff", "--name-only", "--no-renames", "-z"];
    args.extend_from_slice(range);
    let mut paths: Vec<String> = run(dir, &args)?
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(|p| p.replace('\\', "/"))
        .collect();
    paths.sort();
    Ok(paths)
}

fn ref_exists(dir: &Path, r: &str) -> bool {
    run(dir, &["rev-parse", "--verify", "--quiet", r]).is_ok()
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

/// True when every commit of `branch` already has a patch-equivalent commit in `HEAD` (a rebase-merge or
/// cherry-pick rewrote the SHAs). `git cherry` marks unique commits with `+`; the `rev-list` guard keeps a branch
/// with nothing ahead of `HEAD` from being reported as merged by this path (an empty `git cherry` proves nothing).
fn merged_by_patch(root: &Path, branch: &str) -> Result<bool, VcsError> {
    let cherry = run(root, &["cherry", "HEAD", branch])?;
    if cherry.lines().any(|l| l.starts_with('+')) {
        return Ok(false);
    }
    let ahead = run(root, &["rev-list", "--count", &format!("HEAD..{branch}")])?;
    Ok(ahead.trim().parse::<u64>().map(|n| n > 0).unwrap_or(false))
}

/// Whether `git worktree lock` protects the worktree at `path`.
#[cfg(windows)]
fn is_locked(root: &Path, path: &Path) -> Result<bool, VcsError> {
    let git_dir = run(path, &["rev-parse", "--absolute-git-dir"])?;
    Ok(root.join(git_dir).join("locked").exists())
}

/// Git for Windows (seen with 2.48) walks into a junction while it removes a worktree and deletes
/// what the junction points to, so every directory link git does not track is taken away first, as a
/// link. A directory that cannot be read stops the removal: a junction could hide in it.
#[cfg(windows)]
fn unlink_junctions(worktree: &Path) -> Result<(), VcsError> {
    use std::os::windows::fs::FileTypeExt;

    let tracked: Vec<std::path::PathBuf> = run(worktree, &["ls-files", "-s", "-z"])?
        .split('\0')
        .filter(|l| l.starts_with("120000 "))
        .filter_map(|l| l.split_once('\t'))
        .map(|(_, p)| worktree.join(p))
        .collect();
    let io = |e: std::io::Error| VcsError::Io(format!("cannot look for links in the worktree: {e}"));
    let mut dirs = vec![worktree.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).map_err(io)? {
            let entry = entry.map_err(io)?;
            let kind = entry.file_type().map_err(io)?;
            if kind.is_symlink_dir() {
                if !tracked.contains(&entry.path()) {
                    std::fs::remove_dir(entry.path()).map_err(io)?;
                }
            } else if kind.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    Ok(())
}

impl GitCli {
    /// The checks before a worktree is removed: git lists it, nothing is uncommitted and the branch is
    /// merged into the `HEAD` of `root`.
    pub fn worktree_check(&self, root: &Path, path: &Path) -> Result<(), VcsError> {
        // first: asked inside a folder without its `.git`, git answers for the repository around it
        if !self.worktree_listed(root, path)? {
            return Err(VcsError::NotFound(format!(
                "{} is not a git worktree",
                path.display()
            )));
        }
        // long paths here too: what git cannot open it does not report, and would then delete
        let dirty = lines(&run(
            path,
            &[LONG_PATHS[0], LONG_PATHS[1], "status", "--porcelain"],
        )?);
        if !dirty.is_empty() {
            return Err(VcsError::Dirty(dirty));
        }
        let branch = self.current_branch(path)?;
        if run(root, &["merge-base", "--is-ancestor", &branch, "HEAD"]).is_err()
            && !merged_by_patch(root, &branch)?
        {
            return Err(VcsError::Unmerged(branch));
        }
        Ok(())
    }

    /// Whether git still knows `path` as a worktree of `root`; a `prunable` entry is not one.
    pub fn worktree_listed(&self, root: &Path, path: &Path) -> Result<bool, VcsError> {
        let listed = run(root, &["worktree", "list", "--porcelain"])?;
        let Ok(path) = std::fs::canonicalize(path) else {
            return Ok(false);
        };
        Ok(listed
            .replace("\r\n", "\n")
            .split("\n\n")
            .filter(|record| !record.lines().any(|l| l.starts_with("prunable")))
            .filter_map(|record| record.lines().find_map(|l| l.strip_prefix("worktree ")))
            .any(|p| std::fs::canonicalize(p).is_ok_and(|p| p == path)))
    }

    /// Deletes what a removal left of a worktree that git no longer lists. The caller knows that the
    /// removal passed [`Self::worktree_check`]; this refuses anything but a plain directory right under
    /// `worktrees_dir` that no repository claims. Links inside are removed, never followed
    /// (`std::fs::remove_dir_all`, which also takes long paths).
    pub fn remove_leftover(&self, worktrees_dir: &Path, path: &Path) -> Result<(), VcsError> {
        let refuse = |why: &str| Err(VcsError::Io(format!("not removed: {why}")));
        let named = matches!(path.components().next_back(), Some(Component::Normal(_)));
        if !named || path.parent() != Some(worktrees_dir) {
            return refuse("not a directory right under the worktrees directory");
        }
        let meta = std::fs::symlink_metadata(path).map_err(|e| VcsError::Io(e.to_string()))?;
        // a junction counts as a symlink here
        if !meta.is_dir() {
            return refuse("a link or a file, not a directory");
        }
        let git = path.join(".git");
        if git.is_dir() {
            return refuse("it holds a repository of its own");
        }
        if let Ok(text) = std::fs::read_to_string(&git) {
            let gitdir = text.trim().strip_prefix("gitdir:").map(str::trim);
            if gitdir.is_some_and(|d| path.join(d).exists()) {
                return refuse("a repository still knows it as its worktree");
            }
        }
        std::fs::remove_dir_all(path).map_err(|e| VcsError::Io(e.to_string()))
    }

    /// Every path the commits since the merge base of `base` changed, added or deleted, a moved file
    /// with both its old and its new path. Sorted, forward slashes, names never quoted: what
    /// `[[gate]] paths` is matched against.
    pub fn touched_files(&self, dir: &Path, base: &str) -> Result<Vec<String>, VcsError> {
        changed_paths(dir, &[&format!("{base}...HEAD")])
    }

    /// The commits the branch checked out in `dir` adds on top of `base`, oldest first: no merge
    /// commits, and nothing a merge brought in (only first parents are followed).
    pub fn added_commits(&self, dir: &Path, base: &str) -> Result<Vec<Commit>, VcsError> {
        let out = run(
            dir,
            &[
                "log",
                "--first-parent",
                "--no-merges",
                "--reverse",
                // the user's own `log.*` settings must not add text to the records
                "--no-show-signature",
                "--no-color",
                "--encoding=UTF-8",
                "-z",
                "--format=%h%x00%s%x00%B",
                &format!("{base}..HEAD"),
                "--",
            ],
        )?;
        let fields: Vec<&str> = out.split('\0').collect();
        Ok(fields
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| Commit {
                hash: c[0].to_string(),
                subject: c[1].to_string(),
                message: c[2].to_string(),
            })
            .collect())
    }
}

impl Vcs for GitCli {
    fn head(&self, dir: &Path) -> Result<String, VcsError> {
        run(dir, &["rev-parse", "HEAD"])
    }

    fn current_branch(&self, dir: &Path) -> Result<String, VcsError> {
        run(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
    }

    fn worktree_add(&self, root: &Path, path: &Path, branch: &str, base: &str) -> Result<String, VcsError> {
        if path.exists() {
            // Reuse a worktree that is already checked out on the requested branch (restart after abort).
            match self.current_branch(path) {
                Ok(b) if b == branch => return run(root, &["merge-base", branch, base]),
                Ok(b) => {
                    return Err(VcsError::Git(format!(
                        "{} already exists and is on branch {b}, not {branch}",
                        path.display()
                    )))
                }
                Err(_) => {
                    return Err(VcsError::Git(format!(
                        "{} already exists and is not a worktree",
                        path.display()
                    )))
                }
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| VcsError::Io(e.to_string()))?;
        }
        let p = path_str(path);
        if ref_exists(root, &format!("refs/heads/{branch}")) {
            run(root, &["worktree", "add", &p, branch])?;
        } else {
            run(root, &["worktree", "add", "-b", branch, &p, base])?;
        }
        run(root, &["merge-base", branch, base])
    }

    fn worktree_remove(&self, root: &Path, path: &Path) -> Result<(), VcsError> {
        self.worktree_check(root, path)?;
        // a locked worktree is left whole for git to refuse
        #[cfg(windows)]
        if !is_locked(root, path)? {
            unlink_junctions(path)?;
        }
        let p = path_str(path);
        run(root, &[LONG_PATHS[0], LONG_PATHS[1], "worktree", "remove", &p])?;
        Ok(())
    }

    fn status_porcelain(&self, dir: &Path) -> Result<Vec<String>, VcsError> {
        Ok(lines(&run(dir, &["status", "--porcelain"])?))
    }

    fn changed_files(&self, dir: &Path, base: &str) -> Result<Vec<String>, VcsError> {
        let mb = run(dir, &["merge-base", base, "HEAD"])?;
        Ok(lines(&run(dir, &["diff", "--name-only", &mb, "HEAD"])?))
    }

    fn rebase(&self, dir: &Path, onto: &str) -> Result<RebaseOutcome, VcsError> {
        match run(dir, &["rebase", onto]) {
            Ok(_) => Ok(RebaseOutcome::Clean {
                head: self.head(dir)?,
            }),
            Err(VcsError::Git(_)) => {
                let files = lines(&run(dir, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default());
                // never leave a rebase in progress
                let _ = run(dir, &["rebase", "--abort"]);
                Ok(RebaseOutcome::Conflict { files })
            }
            Err(e) => Err(e),
        }
    }

    fn dirty_overlap(&self, root: &Path, base: &str, branch: &str) -> Result<Vec<String>, VcsError> {
        let dirty = changed_paths(root, &["HEAD"])?;
        if dirty.is_empty() {
            return Ok(dirty);
        }
        let branch_files = changed_paths(root, &[&format!("{base}...{branch}")])?;
        Ok(dirty.into_iter().filter(|f| branch_files.contains(f)).collect())
    }

    fn ff_merge(&self, root: &Path, branch: &str) -> Result<String, VcsError> {
        // Untracked files do not block a fast-forward; modified or staged tracked files do,
        // except the factory's own state files...
        let dirty = blocking_dirty(root)?;
        if !dirty.is_empty() {
            return Err(VcsError::Dirty(dirty));
        }
        // ...unless the branch changes the very file: then git refuses the merge (2026-11-13: a
        // dirty `.factory/config.toml`), and that is a dirty main, not a failure of the branch.
        let overlap = self.dirty_overlap(root, "HEAD", branch)?;
        if !overlap.is_empty() {
            return Err(VcsError::Dirty(overlap));
        }
        run(root, &["merge", "--ff-only", branch])?;
        self.head(root)
    }

    fn ls_files(&self, root: &Path) -> Result<Vec<String>, VcsError> {
        let out = run(root, &["ls-files", "-z"])?;
        Ok(out
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(|s| s.replace('\\', "/"))
            .collect())
    }

    fn push(&self, dir: &Path, remote: &str, branch: &str, force_with_lease: bool) -> Result<(), VcsError> {
        let mut args = vec!["push", "-u"];
        if force_with_lease {
            args.push("--force-with-lease");
        }
        args.push(remote);
        args.push(branch);
        run(dir, &args).map(|_| ())
    }

    fn pull_ff(&self, dir: &Path, remote: &str, branch: &str) -> Result<String, VcsError> {
        let dirty = blocking_dirty(dir)?;
        if !dirty.is_empty() {
            return Err(VcsError::Dirty(dirty));
        }
        run(dir, &["pull", "--ff-only", remote, branch])?;
        self.head(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(cwd: &Path, args: &[&str]) {
        run(cwd, args).unwrap();
    }

    #[test]
    fn merged_by_patch_needs_commits_ahead_and_no_unique_patches() {
        let dir = tempfile::Builder::new()
            .prefix("klobuk-vcs-unit-")
            .tempdir()
            .unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "user.email", "t@x"]);
        git(root, &["config", "user.name", "t"]);
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        git(root, &["add", "."]);
        git(root, &["commit", "-q", "-m", "init"]);

        // zero commits ahead: git cherry prints nothing, but that must not count as merged
        git(root, &["branch", "empty", "main"]);
        assert!(!merged_by_patch(root, "empty").unwrap());

        // one unique commit: `+` line, not merged
        git(root, &["checkout", "-q", "-b", "lane"]);
        std::fs::write(root.join("c.txt"), "c\n").unwrap();
        git(root, &["add", "c.txt"]);
        git(root, &["commit", "-q", "-m", "c"]);
        git(root, &["checkout", "-q", "main"]);
        assert!(!merged_by_patch(root, "lane").unwrap());

        // main moves on first, so the cherry-pick below cannot reproduce the lane commit byte for
        // byte (same parent, tree, message and second-resolution timestamps would give the same SHA
        // and make `lane` an ancestor again)
        std::fs::write(root.join("b.txt"), "b\n").unwrap();
        git(root, &["add", "b.txt"]);
        git(root, &["commit", "-q", "-m", "main moves"]);
        assert!(!merged_by_patch(root, "lane").unwrap());

        // the same patch lands on main under a new SHA: merged
        git(root, &["cherry-pick", "lane"]);
        assert!(merged_by_patch(root, "lane").unwrap());
    }
}
