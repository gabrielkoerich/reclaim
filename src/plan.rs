//! Turns a step into what it would do on this machine.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

use crate::{
    config::{Action, Age, Each, Step},
    size::{self, Size},
    worktrees::{self, Worktree},
};

const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

/// A file or folder a step would move to the Trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) path: PathBuf,
    pub(crate) size: Size,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Work {
    Command(String),
    /// Largest first, by what removing each one frees.
    Trash(Vec<Target>),
    /// Worktrees to move to the Trash, each with its size, largest first.
    Worktrees(Vec<(Worktree, Size)>),
}

/// A step that applies to this machine, with what it would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    pub(crate) step: Step,
    pub(crate) work: Work,
}

impl Plan {
    /// What the step would free, or `None` for a command, whose effect is not known ahead.
    pub(crate) fn size(&self) -> Option<Size> {
        match &self.work {
            Work::Command(_) => None,
            Work::Trash(targets) => Some(targets.iter().map(|target| target.size).sum()),
            Work::Worktrees(worktrees) => Some(worktrees.iter().map(|(_, size)| *size).sum()),
        }
    }
}

/// Plans a step, or returns `None` when it does not apply or has nothing to remove.
pub(crate) fn plan(step: &Step, home: &Path, now: SystemTime) -> Option<Plan> {
    if let Some(program) = &step.needs {
        find_program(program)?;
    }
    if let Some(check) = &step.check {
        let passed = Command::new("sh")
            .args(["-c", check])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !passed {
            return None;
        }
    }

    let work = match &step.action {
        Action::Run(command) => Work::Command(command.clone()),
        Action::Trash { patterns, age } => {
            let mut targets: Vec<Target> = matches(patterns, home)
                .into_iter()
                .flat_map(|path| aged(path, *age, now))
                .map(|path| Target {
                    size: size::measure(&path),
                    path,
                })
                .collect();
            if targets.is_empty() {
                return None;
            }
            targets.sort_by(|a, b| {
                let key = |target: &Target| (target.size.frees, target.size.allocated);
                key(b).cmp(&key(a)).then_with(|| a.path.cmp(&b.path))
            });
            Work::Trash(targets)
        }
        Action::Worktrees { roots } => {
            // Resolved, since ~/Projects and ~/projects are one folder on a case-insensitive volume
            let mut roots: Vec<PathBuf> = roots
                .iter()
                .filter_map(|root| expand(root, home).canonicalize().ok())
                .collect();
            roots.sort();
            roots.dedup();
            let mut found: Vec<(Worktree, Size)> = worktrees::landed(&roots)
                .into_iter()
                .filter(|worktree| is_inside(&worktree.path, home))
                .map(|worktree| {
                    let size = size::measure(&worktree.path);
                    (worktree, size)
                })
                .collect();
            if found.is_empty() {
                return None;
            }
            found.sort_by(|(a, a_size), (b, b_size)| {
                b_size
                    .frees
                    .cmp(&a_size.frees)
                    .then_with(|| a.path.cmp(&b.path))
            });
            Work::Worktrees(found)
        }
    };
    Some(Plan {
        step: step.clone(),
        work,
    })
}

fn find_program(program: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|folder| folder.join(program))
        .find(|candidate| candidate.is_file())
}

/// A leading `~/` is the home folder.
fn expand(pattern: &str, home: &Path) -> PathBuf {
    match pattern.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(pattern),
    }
}

/// Strictly inside the home folder, with no `..` to climb back out.
fn is_inside(path: &Path, home: &Path) -> bool {
    path.starts_with(home)
        && path != home
        && !path.components().any(|part| part.as_os_str() == "..")
}

/// Expands the patterns, keeping only what exists strictly inside the home folder.
fn matches(patterns: &[String], home: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for pattern in patterns {
        let expanded = expand(pattern, home);
        let Some(expanded) = expanded.to_str() else {
            continue;
        };
        let Ok(paths) = glob::glob(expanded) else {
            continue;
        };
        for path in paths.flatten() {
            if is_inside(&path, home) && !found.contains(&path) {
                found.push(path);
            }
        }
    }
    found
}

/// Applies the age cutoff to one match: the match itself, or the old files under it.
fn aged(path: PathBuf, age: Option<Age>, now: SystemTime) -> Vec<PathBuf> {
    let Some(age) = age else {
        return vec![path];
    };
    let cutoff = now
        .checked_sub(Duration::from_secs(age.days * SECONDS_PER_DAY))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    match age.each {
        Each::Entry => {
            if is_older(&path, cutoff) {
                vec![path]
            } else {
                Vec::new()
            }
        }
        Each::File => old_files(path, cutoff),
    }
}

fn is_older(path: &Path, cutoff: SystemTime) -> bool {
    fs::symlink_metadata(path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|modified| modified < cutoff)
}

fn old_files(root: PathBuf, cutoff: SystemTime) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut pending: Vec<PathBuf> = vec![root];
    while let Some(current) = pending.pop() {
        let Ok(metadata) = fs::symlink_metadata(&current) else {
            continue;
        };
        if metadata.is_dir() {
            if let Ok(entries) = fs::read_dir(&current) {
                pending.extend(entries.flatten().map(|entry| entry.path()));
            }
        } else if metadata.is_file() && metadata.modified().is_ok_and(|modified| modified < cutoff)
        {
            files.push(current);
        }
    }
    files
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;
    use crate::config::Consent;

    const DAY: Duration = Duration::from_secs(SECONDS_PER_DAY);

    fn trash_step(patterns: &[&str], age: Option<Age>) -> Step {
        Step {
            name: "test".to_owned(),
            group: None,
            needs: None,
            check: None,
            action: Action::Trash {
                patterns: patterns.iter().map(|&pattern| pattern.to_owned()).collect(),
                age,
            },
            consent: Consent::Default,
            note: None,
        }
    }

    fn write(path: &Path, days_old: u32, now: SystemTime) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"data").unwrap();
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(now - DAY * days_old)
            .unwrap();
    }

    fn target_paths(plan: &Plan) -> Vec<PathBuf> {
        let Work::Trash(targets) = &plan.work else {
            panic!("expected a trash plan");
        };
        let mut paths: Vec<PathBuf> = targets.iter().map(|target| target.path.clone()).collect();
        paths.sort();
        paths
    }

    #[test]
    fn a_pattern_matches_whole_entries_under_home() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        write(&home.join(".cache/puppeteer/chrome/bin"), 0, now);

        let plan = plan(&trash_step(&["~/.cache/puppeteer"], None), &home, now).unwrap();
        assert_eq!(target_paths(&plan), [home.join(".cache/puppeteer")]);
        assert!(plan.size().unwrap().allocated > 0);
    }

    #[test]
    fn nothing_matched_is_no_plan() {
        let home = tempfile::tempdir().unwrap();
        let step = trash_step(&["~/.cache/missing"], None);
        assert_eq!(plan(&step, home.path(), SystemTime::now()), None);
    }

    #[test]
    fn a_pattern_cannot_reach_outside_home() {
        let outer = tempfile::tempdir().unwrap();
        let outer = outer.path().canonicalize().unwrap();
        let home = outer.join("home");
        let now = SystemTime::now();
        write(&home.join("keep"), 0, now);
        write(&outer.join("secret"), 0, now);

        let outside = outer.join("secret");
        let step = trash_step(
            &["~/../secret", outside.to_str().unwrap(), "~/", "~/."],
            None,
        );
        assert_eq!(plan(&step, &home, now), None);
    }

    #[test]
    fn each_file_takes_only_old_files() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        write(&home.join("sessions/a/old.jsonl"), 40, now);
        write(&home.join("sessions/a/new.jsonl"), 2, now);
        write(&home.join("sessions/b/old.jsonl"), 31, now);

        let age = Age {
            days: 30,
            each: Each::File,
        };
        let plan = plan(&trash_step(&["~/sessions"], Some(age)), &home, now).unwrap();
        assert_eq!(
            target_paths(&plan),
            [
                home.join("sessions/a/old.jsonl"),
                home.join("sessions/b/old.jsonl")
            ]
        );
    }

    #[test]
    fn each_entry_judges_the_match_itself() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        write(&home.join("jobs/old/file"), 0, now);
        write(&home.join("jobs/new/file"), 0, now);
        File::open(home.join("jobs/old"))
            .unwrap()
            .set_modified(now - DAY * 45)
            .unwrap();

        let age = Age {
            days: 30,
            each: Each::Entry,
        };
        let plan = plan(&trash_step(&["~/jobs/*"], Some(age)), &home, now).unwrap();
        assert_eq!(target_paths(&plan), [home.join("jobs/old")]);
    }

    #[test]
    fn a_missing_program_or_failed_check_is_no_plan() {
        let home = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let mut step = trash_step(&[], None);
        step.action = Action::Run("true".to_owned());

        step.needs = Some("no-such-program-reclaim-test".to_owned());
        assert_eq!(plan(&step, home.path(), now), None);

        step.needs = Some("sh".to_owned());
        step.check = Some("exit 1".to_owned());
        assert_eq!(plan(&step, home.path(), now), None);

        step.check = Some("exit 0".to_owned());
        let planned = plan(&step, home.path(), now).unwrap();
        assert_eq!(planned.work, Work::Command("true".to_owned()));
        assert_eq!(planned.size(), None);
    }
}
