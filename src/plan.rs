//! Turns a step into what it would do on this machine.

use std::{
    collections::HashSet,
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, SystemTime},
};

use glob::MatchOptions;

use crate::{
    cargo::{self, Sweep},
    config::{Action, Age, Each, Step, expand},
    guard::{Guard, Kind},
    rustup,
    size::{self, Size, Tally},
    worktrees::{self, Caution, Worktree},
};

const SECONDS_PER_DAY: u64 = 24 * 60 * 60;

/// Whether what holds a key, a secret or uncommitted work is left alone or taken too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Care {
    Careful,
    Force,
}

/// A file or folder a step would move to the Trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) path: PathBuf,
    pub(crate) size: Size,
    /// A key or secret in it. Such a target is planned only with [`Care::Force`].
    pub(crate) secret: Option<PathBuf>,
    /// What goes when only some of what is in `path` does. Empty when all of `path` goes.
    pub(crate) parts: Vec<PathBuf>,
}

/// Something a step matched and left alone, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Kept {
    pub(crate) path: PathBuf,
    pub(crate) why: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Work {
    Command(String),
    /// Largest first, by what removing each one frees.
    Trash(Vec<Target>),
    /// Worktrees to move to the Trash, each with its size, largest first.
    Worktrees(Vec<(Worktree, Size)>),
    /// Everything the step matched was kept.
    Nothing,
    /// The check of the step failed, and the step has this to say about it.
    Skipped(String),
}

/// A step that applies to this machine, with what it would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    pub(crate) step: Step,
    pub(crate) work: Work,
    pub(crate) kept: Vec<Kept>,
}

impl Plan {
    /// Whether the plan has something to run or move.
    pub(crate) fn has_work(&self) -> bool {
        matches!(
            self.work,
            Work::Command(_) | Work::Trash(_) | Work::Worktrees(_)
        )
    }

    /// The paths the plan would move, for a command none.
    pub(crate) fn paths(&self) -> Vec<&Path> {
        match &self.work {
            Work::Command(_) | Work::Nothing | Work::Skipped(_) => Vec::new(),
            Work::Trash(targets) => targets.iter().map(|target| &*target.path).collect(),
            Work::Worktrees(worktrees) => worktrees
                .iter()
                .map(|(worktree, _)| &*worktree.path)
                .collect(),
        }
    }

    /// What the step would free, or `None` for a command, whose effect is not known ahead.
    pub(crate) fn size(&self) -> Option<Size> {
        match &self.work {
            Work::Command(_) | Work::Nothing | Work::Skipped(_) => None,
            Work::Trash(targets) => Some(targets.iter().map(|target| target.size).sum()),
            Work::Worktrees(worktrees) => Some(worktrees.iter().map(|(_, size)| *size).sum()),
        }
    }
}

/// Whether a path in `outer` is or holds a path in `inner`.
fn holds(outer: &HashSet<&Path>, inner: &[&Path]) -> bool {
    inner
        .iter()
        .any(|path| path.ancestors().any(|folder| outer.contains(folder)))
}

/**
 * Groups the plans whose paths overlap, given the paths of each plan, as indexes. Two plans
 * share a group when a path of one is or holds a path of the other, as `claude-jobs` holds the
 * `tmp` folders of `claude-job-tmp`, so a group runs in one thread and never races itself. In a
 * group, a plan that holds others comes after them. Groups come in the order of their first plan
 **/
pub(crate) fn nested(paths: &[Vec<&Path>]) -> Vec<Vec<usize>> {
    let sets: Vec<HashSet<&Path>> = paths
        .iter()
        .map(|paths| paths.iter().copied().collect())
        .collect();
    let count = paths.len();
    let mut holding: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut group: Vec<usize> = (0..count).collect();
    for (outer, set) in sets.iter().enumerate() {
        for (inner, inner_paths) in paths.iter().enumerate() {
            if outer == inner || !holds(set, inner_paths) {
                continue;
            }
            if let Some(held) = holding.get_mut(outer) {
                held.push(inner);
            }
            // Joins the two groups under the smaller label
            let (from, to) = match (group.get(outer), group.get(inner)) {
                (Some(&a), Some(&b)) => (a.max(b), a.min(b)),
                _ => continue,
            };
            for label in &mut group {
                if *label == from {
                    *label = to;
                }
            }
        }
    }
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for label in 0..count {
        let mut members: Vec<usize> = (0..count)
            .filter(|index| group.get(*index) == Some(&label))
            .collect();
        if members.is_empty() {
            continue;
        }
        let held = |index: &usize| {
            holding.get(*index).map_or(0, |held| {
                held.iter().filter(|inner| members.contains(inner)).count()
            })
        };
        let mut keyed: Vec<(usize, usize)> =
            members.iter().map(|index| (held(index), *index)).collect();
        keyed.sort_unstable();
        members = keyed.into_iter().map(|(_, index)| index).collect();
        groups.push(members);
    }
    groups
}

/// What a plan moves, one entry per target: its path, the paths that go, and its size.
fn entries(plan: &Plan) -> Vec<(&Path, Vec<&Path>, Size)> {
    match &plan.work {
        Work::Command(_) | Work::Nothing | Work::Skipped(_) => Vec::new(),
        Work::Trash(targets) => targets
            .iter()
            .map(|target| (&*target.path, going(target), target.size))
            .collect(),
        Work::Worktrees(worktrees) => worktrees
            .iter()
            .map(|(worktree, size)| (&*worktree.path, vec![&*worktree.path], *size))
            .collect(),
    }
}

/// One thing that goes: who moves it, its path, the paths that go, and its size.
pub(crate) type Going<'a> = (usize, &'a Path, Vec<&'a Path>, Size);

/**
 * How much to take out of the size of each entry, so files that two owners move count once.
 * An entry is taken out of the deepest entry of another owner that holds it. Of two equal
 * paths the earlier owner keeps the size, as [`nested`] runs it first and the later finds the
 * path gone
 **/
pub(crate) fn taken_out(entries: &[Going<'_>]) -> Vec<Size> {
    let mut out = vec![Size::default(); entries.len()];
    for (owner, path, _, size) in entries {
        let holder = entries
            .iter()
            .enumerate()
            .filter(|(_, (other, ..))| other != owner)
            .filter_map(|(outer, (other, _, going, _))| {
                going
                    .iter()
                    .filter(|held| path.starts_with(held) && (path != *held || other > owner))
                    .map(|held| held.components().count())
                    .max()
                    .map(|depth| (depth, outer))
            })
            .max();
        if let Some(taken) = holder.and_then(|(_, outer)| out.get_mut(outer)) {
            *taken += *size;
        }
    }
    out
}

/// The paths that go for a target: its parts, or the whole target when it has none.
pub(crate) fn going(target: &Target) -> Vec<&Path> {
    if target.parts.is_empty() {
        vec![&*target.path]
    } else {
        target.parts.iter().map(|part| &**part).collect()
    }
}

/// Takes out of each target what another plan moves inside it, see [`taken_out`]. The sizes
/// are only for the line of what a pick takes, the report counts again from what moved
pub(crate) fn without_nested(plans: &mut [Plan]) {
    let entries: Vec<Going<'_>> = plans
        .iter()
        .enumerate()
        .flat_map(|(index, plan)| {
            entries(plan)
                .into_iter()
                .map(move |(path, going, size)| (index, path, going, size))
        })
        .collect();
    let mut taken_out = taken_out(&entries).into_iter();
    for plan in plans {
        let sizes: Vec<&mut Size> = match &mut plan.work {
            Work::Command(_) | Work::Nothing | Work::Skipped(_) => Vec::new(),
            Work::Trash(targets) => targets.iter_mut().map(|target| &mut target.size).collect(),
            Work::Worktrees(worktrees) => worktrees.iter_mut().map(|(_, size)| size).collect(),
        };
        for size in sizes {
            let out = taken_out.next().unwrap_or_default();
            *size = size.saturating_sub(out);
        }
    }
}

/// Plans a step, or returns `None` when it does not apply or has nothing to remove.
pub(crate) fn plan(step: &Step, guard: &Guard, now: SystemTime, care: Care) -> Option<Plan> {
    let home = guard.home();
    if let Some(program) = &step.needs {
        find_program(program)?;
    }
    if !passes_check(step) {
        // Said only when the step had something to take, an app that is not installed is no news
        let had_work = match &step.action {
            Action::Trash { patterns, .. } => !matches(patterns, home).is_empty(),
            Action::Run(_)
            | Action::Worktrees { .. }
            | Action::Cargo { .. }
            | Action::Toolchains { .. } => true,
        };
        let reason = step.skipped.clone().filter(|_| had_work)?;
        return Some(Plan {
            step: step.clone(),
            work: Work::Skipped(reason),
            kept: Vec::new(),
        });
    }

    let (work, kept) = match &step.action {
        Action::Run(command) => (Work::Command(command.clone()), Vec::new()),
        Action::Trash {
            patterns,
            age,
            marker,
        } => {
            let mut found = matches(patterns, home);
            if let Some(marker) = marker {
                found.retain(|path| path.join(marker).is_file());
            }
            plan_found(found, *age, now, guard, care)
        }
        Action::Worktrees { roots } => plan_worktrees(roots, guard, care),
        Action::Cargo { roots, days } => plan_cargo(roots, *days, now, guard, care),
        Action::Toolchains { roots } => {
            let rustup_home =
                env::var_os("RUSTUP_HOME").map_or_else(|| home.join(".rustup"), PathBuf::from);
            let unused = rustup::unused(&rustup_home, &resolve(roots, home));
            plan_found(unused, None, now, guard, care)
        }
    };
    if work == Work::Nothing && kept.is_empty() {
        return None;
    }
    Some(Plan {
        step: step.clone(),
        work,
        kept,
    })
}

/// How the step would reach `path`, or `None` when it would not. A command and a worktree
/// step cannot say ahead what they touch, so they never claim a path.
pub(crate) fn claims(step: &Step, path: &Path, home: &Path) -> Option<String> {
    match &step.action {
        Action::Run(_) | Action::Worktrees { .. } | Action::Toolchains { .. } => None,
        Action::Trash { patterns, age, .. } => {
            let matched = matches(patterns, home)
                .into_iter()
                .find(|matched| path.starts_with(matched))?;
            let whole = if matched == path {
                ""
            } else {
                "a folder that holds it, "
            };
            let aged = age.map_or_else(String::new, |age| {
                format!(" once it is {} days old", age.days)
            });
            Some(format!("{whole}matched by its paths{aged}"))
        }
        Action::Cargo { roots, days } => {
            let roots = resolve(roots, home);
            path.ancestors()
                .find(|folder| cargo::is_target(folder))
                .filter(|target| roots.iter().any(|root| target.starts_with(root)))
                .map(|_| format!("cargo build output, what no build of the last {days} days used"))
        }
    }
}

/// Whether the check of the step succeeds, or it has none. Asked again right before the step runs.
pub(crate) fn passes_check(step: &Step) -> bool {
    let Some(check) = &step.check else {
        return true;
    };
    Command::new("sh")
        .args(["-c", check])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Plans the paths a step found: what is on or holds another filesystem stays, then the guard
/// and the age decide.
fn plan_found(
    found: Vec<PathBuf>,
    age: Option<Age>,
    now: SystemTime,
    guard: &Guard,
    care: Care,
) -> (Work, Vec<Kept>) {
    let (targets, mut kept) = trash_targets(found, age, now, size::device(guard.home()));
    let (work, mut refused) = plan_trash(targets, guard, care);
    kept.append(&mut refused);
    (work, kept)
}

/**
 * Why a path stays that is not on the filesystem of the home folder: a mount point, or a path in a
 * mount. Asked before anything in it is read, as reading a network or FUSE mount downloads it
 **/
fn on_other_filesystem(path: &Path, home_device: Option<u64>) -> Option<Kept> {
    let device = fs::symlink_metadata(path).ok()?.dev();
    (Some(device) != home_device).then(|| Kept {
        path: path.to_path_buf(),
        why: "it is on another filesystem".to_owned(),
    })
}

/// Why a path stays that holds a mount. The walk left the mount out, so its size and dates are
/// unknown, and the move to the Trash would carry the mount with it.
fn holds_mount(path: &Path, tally: &Tally) -> Option<Kept> {
    tally.mounts().first().map(|mount| Kept {
        path: path.to_path_buf(),
        why: format!("it holds another filesystem at {}", mount.display()),
    })
}

/// Splits the targets into what may go and what stays, with the reason for each that stays.
fn plan_trash(mut targets: Vec<Target>, guard: &Guard, care: Care) -> (Work, Vec<Kept>) {
    let mut kept: Vec<Kept> = Vec::new();
    targets.retain(|target| {
        let refusal = guard.refusal(&target.path, Kind::Files);
        let why = match (refusal, &target.secret, care) {
            (Some(why), _, _) => why.to_owned(),
            (None, Some(secret), Care::Careful) if *secret == target.path => {
                "it is a key or secret, --force takes it".to_owned()
            }
            (None, Some(secret), Care::Careful) => {
                let inside = secret.strip_prefix(&target.path).unwrap_or(secret);
                format!(
                    "it holds a key or secret ({}), --force takes it",
                    inside.display()
                )
            }
            _ => return true,
        };
        kept.push(Kept {
            path: target.path.clone(),
            why,
        });
        false
    });
    targets.sort_by(|a, b| {
        let key = |target: &Target| (target.size.frees, target.size.allocated);
        key(b).cmp(&key(a)).then_with(|| a.path.cmp(&b.path))
    });
    let work = if targets.is_empty() {
        Work::Nothing
    } else {
        Work::Trash(targets)
    };
    (work, kept)
}

/// The landed worktrees under the roots that may go, and the ones that stay with the reason.
fn plan_worktrees(roots: &[String], guard: &Guard, care: Care) -> (Work, Vec<Kept>) {
    let roots = resolve(roots, guard.home());
    let home_device = size::device(guard.home());
    plan_landed(worktrees::landed(&roots), guard, care, home_device)
}

/// Splits landed worktrees into what may go and what stays. What is on or holds another
/// filesystem stays, as with paths.
fn plan_landed(
    landed: Vec<Worktree>,
    guard: &Guard,
    care: Care,
    home_device: Option<u64>,
) -> (Work, Vec<Kept>) {
    let mut kept: Vec<Kept> = Vec::new();
    let mut found: Vec<(Worktree, Size)> = Vec::new();
    for worktree in landed {
        if let Some(other) = on_other_filesystem(&worktree.path, home_device) {
            kept.push(other);
            continue;
        }

        let refusal = guard.refusal(&worktree.path, Kind::Worktree);
        let why = match (refusal, worktree.caution, care) {
            (Some(why), _, _) => why,
            (None, Some(Caution::Changes), Care::Careful) => {
                "it has uncommitted changes, --force takes it"
            }
            (None, Some(Caution::Secrets), Care::Careful) => {
                "it has an ignored key or secret, --force takes it"
            }
            _ => {
                let tally = Tally::of(&worktree.path);
                match holds_mount(&worktree.path, &tally) {
                    Some(mount) => kept.push(mount),
                    None => found.push((worktree, tally.size())),
                }
                continue;
            }
        };
        kept.push(Kept {
            path: worktree.path,
            why: why.to_owned(),
        });
    }
    found.sort_by(|(a, a_size), (b, b_size)| {
        b_size
            .frees
            .cmp(&a_size.frees)
            .then_with(|| a.path.cmp(&b.path))
    });
    let work = if found.is_empty() {
        Work::Nothing
    } else {
        Work::Worktrees(found)
    };
    (work, kept)
}

/// What no build since the cutoff used in each target folder under the roots. A folder with no
/// layout cargo is known to write goes whole, only when it is named `target` and nothing in it
/// changed since then.
fn plan_cargo(
    roots: &[String],
    days: u64,
    now: SystemTime,
    guard: &Guard,
    care: Care,
) -> (Work, Vec<Kept>) {
    let cutoff = cutoff(days, now);
    let home_device = size::device(guard.home());
    let mut building: Vec<Kept> = Vec::new();
    let mut targets: Vec<Target> = Vec::new();
    for folder in cargo::targets(&resolve(roots, guard.home())) {
        if let Some(kept) = on_other_filesystem(&folder, home_device) {
            building.push(kept);
            continue;
        }
        let parts = match cargo::sweep(&folder, cutoff) {
            Sweep::Building => {
                building.push(Kept {
                    path: folder,
                    why: "a build is running in it".to_owned(),
                });
                continue;
            }
            Sweep::Parts(parts) if parts.is_empty() => continue,
            Sweep::Parts(parts) => parts,
            Sweep::Whole => Vec::new(),
            Sweep::Unknown => {
                let is_old = folder.ends_with("target") && {
                    let tally = Tally::of(&folder);
                    tally.mounts().is_empty()
                        && tally.newest().is_some_and(|newest| newest < cutoff)
                };
                if !is_old {
                    continue;
                }
                Vec::new()
            }
        };
        let mut tally = Tally::default();
        if parts.is_empty() {
            tally.merge(Tally::of(&folder));
        }
        for part in &parts {
            tally.merge(Tally::of(part));
        }
        if let Some(kept) = holds_mount(&folder, &tally) {
            building.push(kept);
            continue;
        }
        targets.push(Target {
            size: tally.size(),
            secret: tally.secret().map(Path::to_path_buf),
            path: folder,
            parts,
        });
    }
    let (work, mut kept) = plan_trash(targets, guard, care);
    kept.append(&mut building);
    (work, kept)
}

/// The roots as real folders, each once: ~/Projects and ~/projects are one folder on a
/// case-insensitive volume.
fn resolve(roots: &[String], home: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = roots
        .iter()
        .filter_map(|root| expand(root, home).canonicalize().ok())
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

fn cutoff(days: u64, now: SystemTime) -> SystemTime {
    now.checked_sub(Duration::from_secs(days * SECONDS_PER_DAY))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// The matches as targets with their sizes, cut down by the age when the step has one, and the
/// matches that stay as they are on or hold another filesystem.
fn trash_targets(
    found: Vec<PathBuf>,
    age: Option<Age>,
    now: SystemTime,
    home_device: Option<u64>,
) -> (Vec<Target>, Vec<Kept>) {
    let cutoff = age.map(|age| cutoff(age.days, now));
    let target = |path: PathBuf, tally: &Tally| Target {
        size: tally.size(),
        secret: tally.secret().map(Path::to_path_buf),
        path,
        parts: Vec::new(),
    };
    let mut targets: Vec<Target> = Vec::new();
    let mut kept: Vec<Kept> = Vec::new();
    for path in found {
        if let Some(other) = on_other_filesystem(&path, home_device) {
            kept.push(other);
            continue;
        }
        match (age.map(|age| age.each), cutoff) {
            // Each file goes alone, and the walk for them never enters a mount
            (Some(Each::File), Some(cutoff)) => {
                for file in old_files(path, cutoff) {
                    let tally = Tally::of(&file);
                    targets.push(target(file, &tally));
                }
            }
            (Some(Each::Entry), Some(cutoff)) => {
                // The newest change anywhere inside, a folder's own date misses those
                let tally = Tally::of(&path);
                if let Some(mount) = holds_mount(&path, &tally) {
                    kept.push(mount);
                } else if tally.newest().is_some_and(|newest| newest < cutoff) {
                    targets.push(target(path, &tally));
                }
            }
            _ => {
                let tally = Tally::of(&path);
                match holds_mount(&path, &tally) {
                    Some(mount) => kept.push(mount),
                    None => targets.push(target(path, &tally)),
                }
            }
        }
    }
    (targets, kept)
}

fn find_program(program: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|folder| folder.join(program))
        .find(|candidate| candidate.is_file())
}

/// Expands the patterns. The guard decides later which matches may go.
fn matches(patterns: &[String], home: &Path) -> Vec<PathBuf> {
    // By device and inode: ~/Projects and ~/projects are one folder on a case-insensitive volume
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let mut found: Vec<PathBuf> = Vec::new();
    // As in a shell, * skips a name that starts with a dot. A hidden folder belongs to a tool,
    // so a pattern reaches one only by naming it
    let options = MatchOptions {
        require_literal_leading_dot: true,
        ..MatchOptions::default()
    };
    for pattern in patterns {
        let expanded = expand(pattern, home);
        let Some(expanded) = expanded.to_str() else {
            continue;
        };
        let Ok(paths) = glob::glob_with(expanded, options) else {
            continue;
        };
        for path in paths.flatten() {
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if seen.insert((metadata.dev(), metadata.ino())) {
                found.push(path);
            }
        }
    }
    found
}

fn old_files(root: PathBuf, cutoff: SystemTime) -> Vec<PathBuf> {
    let Ok(device) = fs::symlink_metadata(&root).map(|metadata| metadata.dev()) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = Vec::new();
    let mut pending: Vec<PathBuf> = vec![root];
    while let Some(current) = pending.pop() {
        let Ok(metadata) = fs::symlink_metadata(&current) else {
            continue;
        };
        if metadata.is_dir() {
            if !size::may_enter(&metadata, device) {
                continue;
            }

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

    #[test]
    fn plans_that_hold_each_other_share_a_group_children_first() {
        let jobs = [
            Path::new("/h/.claude/jobs/a"),
            Path::new("/h/.claude/jobs/b"),
        ];
        let tmp = [Path::new("/h/.claude/jobs/b/tmp")];
        let cache = [Path::new("/h/.cache/x")];
        let deeper = [Path::new("/h/.claude/jobs/b/tmp/run/1")];
        let paths = vec![
            jobs.to_vec(),
            cache.to_vec(),
            tmp.to_vec(),
            Vec::new(),
            deeper.to_vec(),
        ];
        assert_eq!(nested(&paths), [vec![4, 2, 0], vec![1], vec![3]]);
    }

    #[test]
    fn plans_apart_each_get_a_group() {
        let paths = vec![
            vec![Path::new("/h/a")],
            vec![Path::new("/h/ab")],
            vec![Path::new("/h/b")],
        ];
        assert_eq!(
            nested(&paths),
            [vec![0], vec![1], vec![2]],
            "/h/a does not hold /h/ab"
        );
    }

    fn trash_plan(name: &str, targets: &[(&str, u64)]) -> Plan {
        Plan {
            step: Step {
                name: name.to_owned(),
                ..trash_step(&[], None)
            },
            work: Work::Trash(
                targets
                    .iter()
                    .map(|&(path, bytes)| Target {
                        path: PathBuf::from(path),
                        size: Size {
                            allocated: bytes,
                            unique: bytes,
                            frees: bytes,
                        },
                        secret: None,
                        parts: Vec::new(),
                    })
                    .collect(),
            ),
            kept: Vec::new(),
        }
    }

    fn allocated(plans: &[Plan]) -> Vec<u64> {
        plans
            .iter()
            .map(|plan| plan.size().map_or(0, |size| size.allocated))
            .collect()
    }

    #[test]
    fn a_nested_plan_counts_once() {
        let mut plans = vec![
            trash_plan(
                "claude-jobs",
                &[("/h/.claude/jobs/a", 30), ("/h/.claude/jobs/b", 10)],
            ),
            trash_plan("cache", &[("/h/.cache/x", 5)]),
            trash_plan(
                "claude-job-tmp",
                &[("/h/.claude/jobs/a/tmp", 8), ("/h/.claude/jobs/b/tmp", 4)],
            ),
            trash_plan("deeper", &[("/h/.claude/jobs/a/tmp/run", 3)]),
            trash_plan("same", &[("/h/.cache/x", 5)]),
        ];
        plan_sizes_sum_to(&plans, 30 + 10 + 5 + 8 + 4 + 3 + 5);
        without_nested(&mut plans);
        assert_eq!(
            allocated(&plans),
            [30 - 8 + 10 - 4, 5, 8 - 3 + 4, 3, 0],
            "each level counts once, and of two equal paths the one that runs first keeps the size"
        );
        plan_sizes_sum_to(&plans, 30 + 10 + 5);
    }

    fn worktree_plan(path: &str, bytes: u64) -> Plan {
        let worktree = Worktree {
            repository: PathBuf::from("/h/code/repo"),
            path: PathBuf::from(path),
            branch: "done".to_owned(),
            landed: worktrees::Landed::Merged,
            caution: None,
        };
        let size = Size {
            allocated: bytes,
            unique: bytes,
            frees: bytes,
        };
        Plan {
            work: Work::Worktrees(vec![(worktree, size)]),
            ..trash_plan("worktrees", &[])
        }
    }

    #[test]
    fn an_inner_plan_with_parts_is_taken_out_of_the_worktree_that_holds_it() {
        let mut target = trash_plan("rust-target", &[("/h/w/b/target", 6)]);
        if let Work::Trash(targets) = &mut target.work {
            targets[0].parts = vec![PathBuf::from("/h/w/b/target/debug/deps/x")];
        }
        let mut plans = vec![worktree_plan("/h/w/b", 20), target.clone()];
        without_nested(&mut plans);
        assert_eq!(allocated(&plans), [14, 6]);

        // Parts are what goes, so a plan under the folder but beside the parts keeps its size
        let beside = trash_plan("other", &[("/h/w/b/target/release", 2)]);
        let mut plans = vec![target, beside];
        without_nested(&mut plans);
        assert_eq!(allocated(&plans), [6, 2]);
    }

    #[test]
    fn a_worktree_held_by_a_trash_target_is_taken_out_of_it() {
        let mut plans = vec![
            trash_plan("old-code", &[("/h/w", 50)]),
            worktree_plan("/h/w/b", 20),
        ];
        without_nested(&mut plans);
        assert_eq!(allocated(&plans), [30, 20]);
    }

    fn plan_sizes_sum_to(plans: &[Plan], total: u64) {
        assert_eq!(allocated(plans).iter().sum::<u64>(), total, "{plans:#?}");
    }

    fn guard(home: &Path) -> Guard {
        Guard::new(home.to_path_buf(), None)
    }

    const DAY: Duration = Duration::from_secs(SECONDS_PER_DAY);

    fn trash_step(patterns: &[&str], age: Option<Age>) -> Step {
        Step {
            name: "test".to_owned(),
            group: None,
            needs: None,
            check: None,
            skipped: None,
            action: Action::Trash {
                patterns: patterns.iter().map(|&pattern| pattern.to_owned()).collect(),
                age,
                marker: None,
            },
            consent: Consent::Default,
            note: None,
            os: None,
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
    fn a_match_on_another_filesystem_stays_and_is_not_read() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        write(&home.join(".cache/a/blob"), 40, now);
        write(&home.join(".cache/b"), 40, now);
        let device = size::device(&home).unwrap();
        let found = vec![home.join(".cache/a"), home.join(".cache/b")];
        let age = None;

        let (targets, kept) = trash_targets(found.clone(), age, now, Some(device));
        assert_eq!((targets.len(), kept.len()), (2, 0));
        let (targets, kept) = trash_targets(found, age, now, Some(device.wrapping_add(1)));
        assert_eq!(targets, []);
        let reasons: Vec<&str> = kept.iter().map(|kept| &*kept.why).collect();
        assert_eq!(reasons, ["it is on another filesystem"; 2]);
    }

    /// CI mounts a tmpfs at `RECLAIM_TEST_MOUNT`, two levels under a folder that stands for home.
    #[test]
    fn a_match_that_holds_or_is_a_mount_stays() {
        let Some(mount) = env::var_os("RECLAIM_TEST_MOUNT").map(PathBuf::from) else {
            return;
        };
        let holder = mount.parent().unwrap();
        let home = holder.parent().unwrap().to_path_buf();
        let name = holder.file_name().unwrap().to_string_lossy().into_owned();
        fs::write(mount.join("fresh.txt"), "precious").unwrap();
        let now = SystemTime::now();
        let aged = |days| {
            Some(Age {
                days,
                each: Each::Entry,
            })
        };

        // An old entry whose only new file is on the mount, the walk cannot see it
        for age in [aged(0), None] {
            let plan = plan(
                &trash_step(&["~/*"], age),
                &guard(&home),
                now,
                Care::Careful,
            );
            let plan = plan.unwrap();
            assert!(!plan.has_work(), "{plan:?}");
            assert_eq!(
                plan.kept,
                [Kept {
                    path: holder.to_path_buf(),
                    why: format!("it holds another filesystem at {}", mount.display()),
                }]
            );
        }
        let at_the_mount = format!("~/{name}/*");
        let plan = plan(
            &trash_step(&[&at_the_mount], None),
            &guard(&home),
            now,
            Care::Careful,
        )
        .unwrap();
        let why: Vec<&str> = plan.kept.iter().map(|kept| &*kept.why).collect();
        assert_eq!(why, ["it is on another filesystem"]);
        assert_eq!(
            fs::read_to_string(mount.join("fresh.txt")).unwrap(),
            "precious"
        );
    }

    fn landed(path: PathBuf) -> Worktree {
        Worktree {
            repository: path.with_file_name("repo"),
            path,
            branch: "done".to_owned(),
            landed: worktrees::Landed::Merged,
            caution: None,
        }
    }

    #[test]
    fn a_worktree_on_another_filesystem_stays() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let path = home.join("code/feature");
        write(&path.join("src/main.rs"), 0, SystemTime::now());
        let device = size::device(&home);

        let (work, kept) = plan_landed(
            vec![landed(path.clone())],
            &guard(&home),
            Care::Careful,
            device,
        );
        assert!(
            matches!(work, Work::Worktrees(ref found) if found.len() == 1),
            "{work:?}"
        );
        assert_eq!(kept, []);
        let other = device.map(|device| device.wrapping_add(1));
        let (work, kept) = plan_landed(
            vec![landed(path.clone())],
            &guard(&home),
            Care::Careful,
            other,
        );
        assert_eq!(work, Work::Nothing);
        assert_eq!(
            kept,
            [Kept {
                path,
                why: "it is on another filesystem".to_owned(),
            }]
        );
    }

    /// CI mounts a tmpfs at `RECLAIM_TEST_MOUNT`, inside a folder that stands for a worktree.
    #[test]
    fn a_worktree_that_holds_a_mount_stays() {
        let Some(mount) = env::var_os("RECLAIM_TEST_MOUNT").map(PathBuf::from) else {
            return;
        };
        let holder = mount.parent().unwrap().to_path_buf();
        // Two levels up, as a top-level folder of home never goes
        let home = holder.parent().unwrap().parent().unwrap().to_path_buf();
        let device = size::device(&home);
        let (work, kept) = plan_landed(
            vec![landed(holder.clone())],
            &guard(&home),
            Care::Careful,
            device,
        );
        assert_eq!(work, Work::Nothing);
        assert_eq!(
            kept,
            [Kept {
                path: holder,
                why: format!("it holds another filesystem at {}", mount.display()),
            }]
        );
    }

    #[test]
    fn a_pattern_matches_whole_entries_under_home() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        write(&home.join(".cache/puppeteer/chrome/bin"), 0, now);

        let plan = plan(
            &trash_step(&["~/.cache/puppeteer"], None),
            &guard(&home),
            now,
            Care::Careful,
        )
        .unwrap();
        assert_eq!(target_paths(&plan), [home.join(".cache/puppeteer")]);
        assert!(plan.size().unwrap().allocated > 0);
    }

    #[test]
    fn a_match_the_guard_refuses_is_left_out() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        write(&home.join("Documents/taxes/2026.pdf"), 400, now);
        write(&home.join("code/project/.git/HEAD"), 400, now);
        write(&home.join(".cache/tool/blob"), 400, now);

        let step = trash_step(
            &["~/Documents/*", "~/Documents", "~/code/*", "~/.cache/*"],
            None,
        );
        let plan = plan(&step, &guard(&home), now, Care::Careful).unwrap();
        assert_eq!(target_paths(&plan), [home.join(".cache/tool")]);
        let mut kept: Vec<&Path> = plan.kept.iter().map(|kept| &*kept.path).collect();
        kept.sort();
        assert_eq!(
            kept,
            [
                home.join("Documents"),
                home.join("Documents/taxes"),
                home.join("code/project")
            ],
            "each refusal is reported"
        );
    }

    #[test]
    fn a_key_is_kept_unless_forced() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        write(&home.join(".cache/tool/blob"), 400, now);
        write(&home.join(".cache/vault/deep/id_ed25519"), 400, now);
        write(&home.join(".cache/vault/deep/notes"), 400, now);
        write(&home.join(".cache/backup.age"), 400, now);
        let step = trash_step(&["~/.cache/*"], None);

        let careful = plan(&step, &guard(&home), now, Care::Careful).unwrap();
        assert_eq!(target_paths(&careful), [home.join(".cache/tool")]);
        let reasons: Vec<&str> = careful.kept.iter().map(|kept| &*kept.why).collect();
        assert_eq!(
            reasons,
            [
                "it is a key or secret, --force takes it",
                "it holds a key or secret (deep/id_ed25519), --force takes it"
            ]
        );

        let forced = plan(&step, &guard(&home), now, Care::Force).unwrap();
        assert_eq!(
            target_paths(&forced),
            [
                home.join(".cache/backup.age"),
                home.join(".cache/tool"),
                home.join(".cache/vault")
            ]
        );
        assert_eq!(forced.kept, [], "force leaves no key behind");
    }

    #[test]
    fn a_marker_keeps_the_step_to_real_build_folders() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        write(&home.join("code/stale/target/CACHEDIR.TAG"), 40, now);
        write(&home.join("code/stale/target/debug/app"), 40, now);
        write(&home.join("code/active/target/CACHEDIR.TAG"), 40, now);
        write(&home.join("code/active/target/debug/app"), 1, now);
        write(&home.join("code/docs/target/chapter.md"), 40, now);
        write(&home.join("code/.tool/target/CACHEDIR.TAG"), 40, now);
        File::open(home.join("code/.tool/target"))
            .unwrap()
            .set_modified(now - DAY * 40)
            .unwrap();
        // A folder's own date counts as a change, and these were all made a moment ago
        for folder in [
            "stale/target",
            "stale/target/debug",
            "active/target",
            "docs/target",
        ] {
            File::open(home.join("code").join(folder))
                .unwrap()
                .set_modified(now - DAY * 40)
                .unwrap();
        }

        let mut step = trash_step(
            &["~/code/*/target", "~/CODE/*/target"],
            Some(Age {
                days: 14,
                each: Each::Entry,
            }),
        );
        let Action::Trash { marker, .. } = &mut step.action else {
            panic!("expected a trash step");
        };
        *marker = Some("CACHEDIR.TAG".to_owned());

        let plan = plan(&step, &guard(&home), now, Care::Careful).unwrap();
        assert_eq!(
            target_paths(&plan),
            [home.join("code/stale/target")],
            "an active build, a folder with no marker, a hidden folder and a second spelling stay"
        );
    }

    #[test]
    fn a_cargo_step_takes_parts_of_a_live_folder_and_an_unreadable_one_only_as_target() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        let tag = "Signature: 8a477f597d28d172789f06886806bc55\n# created by cargo\n";
        let unit = |folder: &str, hash: &str, days_old: u32| {
            let fingerprint = home.join(folder).join("debug/.fingerprint").join(hash);
            write(&fingerprint.join("lib-x.json"), days_old, now);
            fs::write(fingerprint.join("lib-x.json"), "{\"deps\":[]}").unwrap();
            fs::write(fingerprint.join("lib-x"), "").unwrap();
            for name in ["lib-x.json", "lib-x"] {
                File::options()
                    .write(true)
                    .open(fingerprint.join(name))
                    .unwrap()
                    .set_modified(now - DAY * days_old)
                    .unwrap();
            }
        };
        for folder in [
            "code/live/target",
            "code/odd/build-out",
            "code/plain/target",
        ] {
            write(&home.join(folder).join("CACHEDIR.TAG"), 40, now);
            fs::write(home.join(folder).join("CACHEDIR.TAG"), tag).unwrap();
        }
        write(&home.join("code/live/target/debug/.cargo-lock"), 40, now);
        unit("code/live/target", "new-aaaaaaaaaaaaaaaa", 0);
        unit("code/live/target", "old-bbbbbbbbbbbbbbbb", 40);
        // No profile folder in these two, so only their age can say anything
        for folder in ["code/odd/build-out", "code/plain/target"] {
            write(&home.join(folder).join("blob"), 40, now);
            for path in [home.join(folder).join("CACHEDIR.TAG"), home.join(folder)] {
                File::open(path)
                    .unwrap()
                    .set_modified(now - DAY * 40)
                    .unwrap();
            }
        }

        let mut step = trash_step(&[], None);
        step.action = Action::Cargo {
            roots: vec!["~/code".to_owned()],
            days: 14,
        };
        let plan = plan(&step, &guard(&home), now, Care::Careful).unwrap();
        let Work::Trash(targets) = &plan.work else {
            panic!("expected a trash plan");
        };
        let mut found: Vec<(&Path, &[PathBuf])> = targets
            .iter()
            .map(|target| (&*target.path, &*target.parts))
            .collect();
        found.sort();
        let old = home.join("code/live/target/debug/.fingerprint/old-bbbbbbbbbbbbbbbb");
        assert_eq!(
            found,
            [
                (&*home.join("code/live/target"), &[old][..]),
                (&*home.join("code/plain/target"), &[][..]),
            ],
            "a folder cargo tagged under another name stays when its layout is not known"
        );
    }

    #[test]
    fn a_step_claims_what_its_paths_match_and_what_is_inside() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        write(&home.join(".cache/tool/deep/blob"), 0, now);
        write(&home.join(".cache/other/blob"), 0, now);
        let age = Age {
            days: 30,
            each: Each::Entry,
        };
        let step = trash_step(&["~/.cache/tool"], Some(age));

        assert_eq!(
            claims(&step, &home.join(".cache/tool"), &home).as_deref(),
            Some("matched by its paths once it is 30 days old")
        );
        assert_eq!(
            claims(&step, &home.join(".cache/tool/deep/blob"), &home).as_deref(),
            Some("a folder that holds it, matched by its paths once it is 30 days old")
        );
        assert_eq!(claims(&step, &home.join(".cache/other"), &home), None);
    }

    #[test]
    fn force_never_lifts_a_refusal_of_the_guard() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        write(&home.join("Documents/taxes/2026.pdf"), 400, now);
        let step = trash_step(&["~/Documents/*", "~/Documents"], None);
        let forced = plan(&step, &guard(&home), now, Care::Force).unwrap();
        assert_eq!(forced.work, Work::Nothing);
        assert_eq!(forced.kept.len(), 2);
    }

    #[test]
    fn nothing_matched_is_no_plan() {
        let home = tempfile::tempdir().unwrap();
        let step = trash_step(&["~/.cache/missing"], None);
        assert_eq!(
            plan(&step, &guard(home.path()), SystemTime::now(), Care::Careful),
            None
        );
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
        let plan = plan(&step, &guard(&home), now, Care::Careful).unwrap();
        assert_eq!(plan.work, Work::Nothing);
        // The file outside is reached by two patterns and reported once
        let outside_kept = plan
            .kept
            .iter()
            .filter(|kept| kept.path.ends_with("secret"))
            .count();
        assert_eq!(outside_kept, 1, "{:?}", plan.kept);
        assert_eq!(plan.kept.len(), 2, "the file outside and the home folder");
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
        let plan = plan(
            &trash_step(&["~/sessions"], Some(age)),
            &guard(&home),
            now,
            Care::Careful,
        )
        .unwrap();
        assert_eq!(
            target_paths(&plan),
            [
                home.join("sessions/a/old.jsonl"),
                home.join("sessions/b/old.jsonl")
            ]
        );
    }

    #[test]
    fn each_entry_takes_a_folder_only_when_nothing_inside_is_recent() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        let age_all = |folder: &Path| {
            for path in [folder.to_path_buf(), folder.parent().unwrap().to_path_buf()] {
                File::open(path)
                    .unwrap()
                    .set_modified(now - DAY * 45)
                    .unwrap();
            }
        };
        write(&home.join("jobs/old/file"), 45, now);
        write(&home.join("jobs/new/file"), 0, now);
        write(&home.join("jobs/old-folder-new-file/deep/file"), 0, now);
        age_all(&home.join("jobs/old-folder-new-file/deep"));
        File::open(home.join("jobs/old"))
            .unwrap()
            .set_modified(now - DAY * 45)
            .unwrap();

        let age = Age {
            days: 30,
            each: Each::Entry,
        };
        let plan = plan(
            &trash_step(&["~/jobs/*"], Some(age)),
            &guard(&home),
            now,
            Care::Careful,
        )
        .unwrap();
        assert_eq!(target_paths(&plan), [home.join("jobs/old")]);
    }

    #[test]
    fn a_missing_program_or_failed_check_is_no_plan() {
        let home = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let mut step = trash_step(&[], None);
        step.action = Action::Run("true".to_owned());

        step.needs = Some("no-such-program-reclaim-test".to_owned());
        assert_eq!(plan(&step, &guard(home.path()), now, Care::Careful), None);

        step.needs = Some("sh".to_owned());
        step.check = Some("exit 1".to_owned());
        assert_eq!(plan(&step, &guard(home.path()), now, Care::Careful), None);

        step.check = Some("exit 0".to_owned());
        let planned = plan(&step, &guard(home.path()), now, Care::Careful).unwrap();
        assert_eq!(planned.work, Work::Command("true".to_owned()));
        assert_eq!(planned.size(), None);
    }

    #[test]
    fn a_failed_check_is_reported_when_the_step_says_why_and_had_work() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let now = SystemTime::now();
        write(&home.join("Library/Caches/app/blob"), 0, now);

        let mut step = trash_step(&["~/Library/Caches/app"], None);
        step.check = Some("exit 1".to_owned());
        assert_eq!(
            plan(&step, &guard(&home), now, Care::Careful),
            None,
            "silent without a message"
        );

        step.skipped = Some("the app is open".to_owned());
        let planned = plan(&step, &guard(&home), now, Care::Careful).unwrap();
        assert_eq!(planned.work, Work::Skipped("the app is open".to_owned()));
        assert!(home.join("Library/Caches/app/blob").exists());

        let mut absent = trash_step(&["~/Library/Caches/not-installed"], None);
        absent.check = Some("exit 1".to_owned());
        absent.skipped = Some("the app is open".to_owned());
        assert_eq!(
            plan(&absent, &guard(&home), now, Care::Careful),
            None,
            "an app with no cache is no news"
        );
    }

    #[test]
    fn the_app_check_passes_only_when_pgrep_finds_no_process() {
        let mut step = trash_step(&[], None);
        let check = |name: &str| format!("pgrep -x '{name}'; [ $? -eq 1 ]");

        step.check = Some(check("no-such-process-reclaim-test"));
        assert!(passes_check(&step), "nothing by that name runs");

        // pgrep leaves its own ancestors out, so the test starts a process of its own to find
        let mut sleeper = Command::new("sleep").arg("30").spawn().unwrap();
        step.check = Some(check("sleep"));
        let passed = passes_check(&step);
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        assert!(!passed, "a running process must fail the check");

        step.check = Some("no-such-pgrep-reclaim-test -x x; [ $? -eq 1 ]".to_owned());
        assert!(!passes_check(&step), "a missing pgrep must not pass");
    }
}
