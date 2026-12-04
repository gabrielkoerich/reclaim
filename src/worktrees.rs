//! Finds git worktrees whose branch is already in the default branch.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// How deep under a root a repository is looked for.
const REPOSITORY_DEPTH: usize = 3;

/// Why a worktree is no longer needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Landed {
    /// The default branch contains the branch.
    Merged,
    /// The default branch has one commit with the same changes.
    Squashed,
}

/// A linked worktree with a clean tree, on a branch that has landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Worktree {
    /// The main checkout the worktree belongs to.
    pub(crate) repository: PathBuf,
    pub(crate) path: PathBuf,
    pub(crate) branch: String,
    pub(crate) landed: Landed,
}

/// Every worktree that can go, in the repositories under `roots`.
pub(crate) fn landed(roots: &[PathBuf]) -> Vec<Worktree> {
    let mut found: Vec<Worktree> = Vec::new();
    for repository in roots.iter().flat_map(|root| repositories(root)) {
        found.extend(landed_in(&repository));
    }
    found
}

/// Drops the records of worktrees whose folder is gone.
pub(crate) fn prune(repository: &Path) -> bool {
    git(repository, &["worktree", "prune"]).is_some()
}

/// The main checkouts under `root`: folders with a `.git` folder, not looked into further.
fn repositories(root: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut pending: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((folder, depth)) = pending.pop() {
        if folder.join(".git").is_dir() {
            found.push(folder);
            continue;
        }
        if depth == REPOSITORY_DEPTH {
            continue;
        }
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            let is_folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if is_folder && !hidden && entry.file_name() != "node_modules" {
                pending.push((entry.path(), depth + 1));
            }
        }
    }
    found.sort();
    found
}

fn landed_in(repository: &Path) -> Vec<Worktree> {
    let Some(target) = default_branch(repository) else {
        return Vec::new();
    };
    let Some(listing) = git(repository, &["worktree", "list", "--porcelain"]) else {
        return Vec::new();
    };

    // The first record is the main checkout, which is never a candidate
    let mut found: Vec<Worktree> = Vec::new();
    for record in listing.split("\n\n").skip(1) {
        let field = |name: &str| {
            record
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
        };
        let flagged = |name: &str| {
            record
                .lines()
                .any(|line| line.split(' ').next() == Some(name))
        };
        let (Some(path), Some(branch)) = (field("worktree"), field("branch")) else {
            continue;
        };
        let Some(branch) = branch.strip_prefix("refs/heads/") else {
            continue;
        };
        let path = PathBuf::from(path);
        if flagged("locked") || flagged("prunable") || !is_clean(&path) {
            continue;
        }
        if let Some(landed) = how_landed(repository, branch, &target) {
            found.push(Worktree {
                repository: repository.to_path_buf(),
                path,
                branch: branch.to_owned(),
                landed,
            });
        }
    }
    found
}

/// The branch the remote calls its default, or a local `main` or `master`.
fn default_branch(repository: &Path) -> Option<String> {
    if let Some(remote) = git(
        repository,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    ) {
        return Some(remote);
    }
    ["refs/heads/main", "refs/heads/master"]
        .into_iter()
        .find(|name| git(repository, &["rev-parse", "--verify", "--quiet", name]).is_some())
        .map(str::to_owned)
}

/// No change to a tracked file and no untracked file. Ignored files, such as build output, pass.
fn is_clean(worktree: &Path) -> bool {
    git(worktree, &["status", "--porcelain"]).is_some_and(|changes| changes.is_empty())
}

fn how_landed(repository: &Path, branch: &str, target: &str) -> Option<Landed> {
    // The full name, a short one is ambiguous when a file is named like the branch
    let branch = format!("refs/heads/{branch}");
    let is_ancestor = git(
        repository,
        &["merge-base", "--is-ancestor", &branch, target],
    )
    .is_some();
    if is_ancestor {
        // A branch that never moved is new, not merged
        let moves = git(
            repository,
            &["reflog", "show", "--format=%H", &branch, "--"],
        )?;
        return (moves.lines().count() > 1).then_some(Landed::Merged);
    }

    // As git-extras does: a commit with the tree of the branch on top of the merge base is
    // one that `git cherry` finds in the target when the branch was squashed into it
    let base = git(repository, &["merge-base", target, &branch])?;
    let tree = git(repository, &["rev-parse", &format!("{branch}^{{tree}}")])?;
    let squash = git(
        repository,
        &[
            "-c",
            "user.name=reclaim",
            "-c",
            "user.email=reclaim@localhost",
            "commit-tree",
            &tree,
            "-p",
            &base,
            "-m",
            "_",
        ],
    )?;
    let cherry = git(repository, &["cherry", target, &squash])?;
    cherry.starts_with('-').then_some(Landed::Squashed)
}

/// Runs git in `folder` and returns its trimmed output, or `None` when it fails.
fn git(folder: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITY: [&str; 4] = ["-c", "user.name=test", "-c", "user.email=test@localhost"];

    fn run(folder: &Path, args: &[&str]) {
        let all: Vec<&str> = IDENTITY.iter().chain(args).copied().collect();
        assert!(
            git(folder, &all).is_some(),
            "git {args:?} failed in {}",
            folder.display()
        );
    }

    fn commit(folder: &Path, file: &str, text: &str) {
        fs::write(folder.join(file), text).unwrap();
        run(folder, &["add", "."]);
        run(folder, &["commit", "--quiet", "-m", file]);
    }

    /// A repository on `main` with one commit, under a root folder.
    fn repository() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let repository = root.path().canonicalize().unwrap().join("code/project");
        fs::create_dir_all(&repository).unwrap();
        run(&repository, &["init", "--quiet", "--initial-branch=main"]);
        commit(&repository, "base", "base");
        (root, repository)
    }

    fn add_worktree(repository: &Path, branch: &str) -> PathBuf {
        let path = repository.parent().unwrap().join(format!("wt-{branch}"));
        let path_text = path.to_str().unwrap();
        run(
            repository,
            &["worktree", "add", "--quiet", "-b", branch, path_text],
        );
        path
    }

    fn found(repository: &Path) -> Vec<(String, Landed)> {
        let root = repository.parent().unwrap().parent().unwrap().to_path_buf();
        landed(&[root])
            .into_iter()
            .map(|worktree| (worktree.branch, worktree.landed))
            .collect()
    }

    #[test]
    fn a_merged_branch_is_found() {
        let (_root, repository) = repository();
        let worktree = add_worktree(&repository, "feature");
        commit(&worktree, "feature", "work");
        assert_eq!(found(&repository), [], "not merged yet");

        run(
            &repository,
            &["merge", "--quiet", "--no-ff", "-m", "merge", "feature"],
        );
        assert_eq!(found(&repository), [("feature".to_owned(), Landed::Merged)]);
    }

    #[test]
    fn a_squashed_branch_is_found() {
        let (_root, repository) = repository();
        let worktree = add_worktree(&repository, "feature");
        commit(&worktree, "one", "1");
        commit(&worktree, "two", "2");
        commit(&repository, "other", "main moved on");

        run(&repository, &["merge", "--quiet", "--squash", "feature"]);
        run(
            &repository,
            &["commit", "--quiet", "-m", "squashed feature"],
        );
        assert_eq!(
            found(&repository),
            [("feature".to_owned(), Landed::Squashed)]
        );
    }

    #[test]
    fn a_worktree_with_changes_is_kept() {
        let (_root, repository) = repository();
        let worktree = add_worktree(&repository, "feature");
        commit(&worktree, "feature", "work");
        run(&repository, &["merge", "--quiet", "feature"]);

        fs::write(worktree.join("notes"), "not committed").unwrap();
        assert_eq!(found(&repository), [], "an untracked file keeps it");
        fs::remove_file(worktree.join("notes")).unwrap();
        fs::write(worktree.join("feature"), "edited").unwrap();
        assert_eq!(found(&repository), [], "a modified file keeps it");
    }

    #[test]
    fn new_detached_and_locked_worktrees_are_kept() {
        let (_root, repository) = repository();
        add_worktree(&repository, "just-created");

        let detached = repository.parent().unwrap().join("wt-detached");
        let detached_text = detached.to_str().unwrap();
        run(
            &repository,
            &["worktree", "add", "--quiet", "--detach", detached_text],
        );

        let locked = add_worktree(&repository, "locked");
        commit(&locked, "locked", "work");
        run(&repository, &["merge", "--quiet", "locked"]);
        run(&repository, &["worktree", "lock", locked.to_str().unwrap()]);

        assert_eq!(found(&repository), []);
    }

    #[test]
    fn prune_forgets_a_worktree_whose_folder_is_gone() {
        let (_root, repository) = repository();
        let worktree = add_worktree(&repository, "feature");
        fs::remove_dir_all(&worktree).unwrap();
        assert!(prune(&repository));
        let listing = git(&repository, &["worktree", "list", "--porcelain"]).unwrap();
        assert!(!listing.contains("wt-feature"), "still listed: {listing}");
    }
}
