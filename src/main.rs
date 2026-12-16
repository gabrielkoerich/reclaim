//! Finds and frees disk space on a developer machine.

mod bin;
mod cargo;
mod config;
mod guard;
mod pick;
mod plan;
mod pool;
mod report;
mod rustup;
mod secrets;
mod size;
mod ui;
mod volume;
mod worktrees;

use std::{
    cmp::Reverse,
    collections::HashSet,
    env, fs,
    io::{self, IsTerminal},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    ptr,
    time::SystemTime,
};

use anyhow::{Context, Result, bail};

use crate::{
    config::{Action, Consent, Os, Step},
    guard::{Guard, Kind},
    pick::Row,
    plan::{Care, Kept, Plan, Target, Work},
    report::{
        Emptying, Report,
        outcome::{Moved, Outcome, Ran, Status},
    },
    size::{Human, Size, Tally},
    ui::{Block, Color, Paint, Spinner},
    worktrees::{Caution, Landed, Worktree},
};

const USAGE: &str = "\
usage: reclaim [-n | --yes] [--force] [--min SIZE] [--days N] [--empty-trash] [name ...]
       reclaim du [-s] [-a] [path ...]
       reclaim why path
       reclaim --list

Measures every step at once, then shows a checklist of the steps that have work.
Tick the ones to take, then they run at once. Files go to the Trash.
In the checklist: arrows or j k move, space ticks, a ticks all, enter takes,
q quits. A paste never ticks or takes. At the end a report says what was
cleaned, what is in the Trash and what was not cleaned.
Without a terminal it asks for numbers instead, such as 1 3 5-7, all or none.

  -n, --dry-run   print the plan and change nothing
  -y, --yes       take every step with no checklist, except the always-ask and forced ones,
                  which still need a tick
  -f, --force     also take what holds a key or secret, and merged worktrees with changes,
                  and allow the forced steps, such as hf-cache, when named
      --min SIZE  skip what frees less, such as 500M or 1G
      --days N    use N days as the age for every step that has one
      --empty-trash  empty the Trash at the end
      --list      list the steps and stop
  -V, --version   print the version
  name            a step or a group, to run only those

Steps come from the built-in list and from ~/.config/reclaim/steps.toml.
A size such as `18.2G (frees 3.1G)` means copy-on-write clones elsewhere keep the rest.

reclaim du lists what is in a folder, largest first, with three sizes:
  du     blocks allocated, as du counts them, every clone in full
  real   the same with blocks shared inside the entry counted once
  frees  what removing the entry gives back
  modified  the last day anything in the entry changed
  -s     one line per path, not one per entry in it
  -a     list every entry, not one line for all that are under 1M

reclaim why says whether a path may go to the Trash, and which steps would take it.";

/// How many targets of one step are listed before the rest share a line.
const LISTED_TARGETS: usize = 8;

/// A target smaller than this is not worth a line of its own.
const LISTED_MIN_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Ask,
    DryRun,
    Yes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trash {
    Keep,
    Empty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Depth {
    /// One line per entry of each folder given.
    Entries,
    /// One line per path given.
    Summary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rows {
    /// Entries under a megabyte share one line.
    Large,
    All,
}

#[derive(Debug)]
enum Request {
    Help,
    Version,
    List,
    Du(Depth, Rows, Vec<PathBuf>),
    Why(PathBuf),
    Clean(Clean),
}

#[derive(Debug)]
struct Clean {
    care: Care,
    mode: Mode,
    trash: Trash,
    min: u64,
    /// Replaces the age of every step that has one.
    days: Option<u64>,
    names: Vec<String>,
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Request> {
    let mut clean = Clean {
        mode: Mode::Ask,
        care: Care::Careful,
        trash: Trash::Keep,
        min: 0,
        days: None,
        names: Vec::new(),
    };
    let mut list = false;
    let (mut dry_run, mut yes) = (false, false);
    let mut args = args.into_iter().peekable();
    if args.next_if(|arg| arg == "du").is_some() {
        return parse_du(args);
    }
    if args.next_if(|arg| arg == "why").is_some() {
        let path = args.next().context("why needs a path")?;
        return Ok(Request::Why(PathBuf::from(path)));
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Request::Help),
            "-V" | "--version" => return Ok(Request::Version),
            "-n" | "--dry-run" => dry_run = true,
            "-y" | "--yes" => yes = true,
            "--ask" => (dry_run, yes) = (false, false),
            "-f" | "--force" => clean.care = Care::Force,
            "--empty-trash" => clean.trash = Trash::Empty,
            "--list" => list = true,
            "--min" => {
                let value = args.next().context("--min needs a size, such as 500M")?;
                clean.min = size::parse(&value)
                    .with_context(|| format!("--min {value}: not a size, try 500M or 1G"))?;
            }
            "--days" => {
                let value = args.next().context("--days needs a number of days")?;
                let days: u64 = value
                    .parse()
                    .with_context(|| format!("--days {value}: not a number of days"))?;
                clean.days = Some(days);
            }
            option if option.starts_with('-') => bail!("unknown option {option}"),
            _ => clean.names.push(arg),
        }
    }
    clean.mode = match (dry_run, yes) {
        (true, true) => bail!("use one of -n and --yes"),
        (true, false) => Mode::DryRun,
        (false, true) => Mode::Yes,
        (false, false) => Mode::Ask,
    };
    Ok(if list {
        Request::List
    } else {
        Request::Clean(clean)
    })
}

fn parse_du(args: impl Iterator<Item = String>) -> Result<Request> {
    let mut depth = Depth::Entries;
    let mut rows = Rows::Large;
    let mut paths: Vec<PathBuf> = Vec::new();
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Request::Help),
            "-s" => depth = Depth::Summary,
            "-a" => rows = Rows::All,
            option if option.starts_with('-') => bail!("unknown option {option}"),
            _ => paths.push(PathBuf::from(arg)),
        }
    }
    if paths.is_empty() {
        paths.push(PathBuf::from("."));
    }
    Ok(Request::Du(depth, rows, paths))
}

/// The steps to run on `os`: the named ones, or every step that is not opt-in. Naming a forced
/// step without `--force`, or a step of another system, is an error.
fn select(steps: Vec<Step>, names: &[String], forced: bool, os: Os) -> Result<Vec<Step>> {
    for name in names {
        let named: Vec<&Step> = steps
            .iter()
            .filter(|step| &step.name == name || step.group.as_ref() == Some(name))
            .collect();
        let elsewhere = named
            .iter()
            .find_map(|step| step.os.filter(|_| !step.runs_on(os)));
        if let Some(only) = elsewhere
            && !named.iter().any(|step| step.runs_on(os))
        {
            bail!("{name} runs only on {}, see reclaim --list", only.name());
        }
    }
    let steps: Vec<Step> = steps.into_iter().filter(|step| step.runs_on(os)).collect();
    if names.is_empty() {
        return Ok(steps
            .into_iter()
            .filter(|step| !matches!(step.consent, Consent::OptIn | Consent::Forced))
            .collect());
    }
    let refused = steps
        .iter()
        .find(|step| step.consent == Consent::Forced && !forced && names.contains(&step.name));
    if let Some(step) = refused {
        bail!("{} runs only with --force", step.name);
    }

    for name in names {
        let known = steps
            .iter()
            .any(|step| &step.name == name || step.group.as_ref() == Some(name));
        if !known {
            bail!("no step or group named {name}, see reclaim --list");
        }
    }
    Ok(steps
        .into_iter()
        .filter(|step| {
            names.contains(&step.name)
                || step
                    .group
                    .as_ref()
                    .is_some_and(|group| names.contains(group))
        })
        .filter(|step| forced || step.consent != Consent::Forced)
        .collect())
}

/// What macOS holds on the volume and gives back on its own, which no step can free.
fn say_held(home: &Path, paint: Paint) {
    if let Some(purgeable) = volume::purgeable_bytes(home).filter(|bytes| *bytes > 0) {
        ui::say(&paint.dim(&format!(
            "{} more is purgeable, macOS frees it when the disk runs low",
            Human(purgeable)
        )));
    }
    match volume::local_snapshots() {
        0 => {}
        count => ui::say(&paint.dim(&format!(
            "{count} Time Machine local snapshots keep deleted files until macOS removes them"
        ))),
    }
}

fn free_text(home: &Path) -> String {
    volume::free_bytes(home).map_or_else(|| "unknown".to_owned(), |bytes| Human(bytes).to_string())
}

struct Session {
    mode: Mode,
    guard: Guard,
    answers: ui::Answers,
    paint: Paint,
}

impl Session {
    /// What a plan does in a few words, such as `16 items` or the command it runs.
    fn summary(&self, plan: &Plan) -> String {
        let home = self.guard.home();
        match &plan.work {
            Work::Nothing | Work::Skipped(_) => String::new(),
            Work::Command(command) => command.clone(),
            Work::Trash(targets) => match targets.as_slice() {
                [only] if only.parts.is_empty() => ui::short(&only.path, home),
                [only] => format!(
                    "{} items no recent build used in {}",
                    only.parts.len(),
                    ui::short(&only.path, home)
                ),
                many => format!("{} items", many.len()),
            },
            Work::Worktrees(worktrees) => match worktrees.len() {
                1 => "1 worktree, the branch stays".to_owned(),
                many => format!("{many} worktrees, the branches stay"),
            },
        }
    }

    /// The line a plan is shown and run under, such as `trash 8.3G rustup-toolchains: 16 items`.
    fn what(&self, plan: &Plan) -> String {
        let name = self.paint.bold(&plan.step.name);
        let summary = self.summary(plan);
        match plan.size() {
            Some(size) => format!("trash {} {name}: {summary}", self.paint.size(size)),
            None => format!("run {name}: {summary}"),
        }
    }

    /// The line of a plan in the checklist, with what it keeps and warns about under it. The
    /// names are padded to `width`, and `shared` leaves room for a `frees` column.
    fn row(&self, plan: &Plan, width: usize, shared: bool) -> Row {
        let step = &plan.step;
        let frees = match plan.size() {
            Some(size) if size.is_mostly_shared() => format!("frees {}", Human(size.frees)),
            Some(_) | None => String::new(),
        };
        let frees = if shared {
            format!(" {frees:<13}")
        } else {
            String::new()
        };
        let size = match plan.size() {
            Some(size) => self
                .paint
                .yellow(&format!("{:>7}{frees}", Human(size.allocated))),
            None => self.paint.dim(&format!("{:>7}{frees}", "run")),
        };
        let forced = if step.consent == Consent::Forced {
            self.paint.red("forced ")
        } else {
            String::new()
        };
        let line = format!(
            "{size}  {}  {forced}{}",
            self.paint.bold(&format!("{:<width$}", step.name)),
            self.paint.dim(&self.summary(plan))
        );
        let mut below = Block::default();
        if let Some(note) = &step.note {
            below.say(&format!("  {}", self.paint.dim(note)));
        }
        self.describe_secrets(plan, &mut below);
        self.describe_kept(step, &plan.kept, &mut below);
        Row {
            line,
            below: below
                .lines()
                .into_iter()
                .map(|line| format!("    {line}"))
                .collect(),
        }
    }

    fn kept(&self, path: &Path, why: &str, outcome: &mut Outcome, out: &mut Block) {
        let kept = self.paint.red("kept");
        out.say(&format!(
            "  {kept} {}: {why}",
            ui::short(path, self.guard.home())
        ));
        outcome.kept(Kept {
            path: path.to_path_buf(),
            why: why.to_owned(),
        });
    }

    /// Moves the paths the guard still allows to the Trash, for the step called `name`, and
    /// returns the ones that went.
    fn trash<'a>(
        &self,
        name: &str,
        paths: &[&'a Path],
        kind: Kind,
        outcome: &mut Outcome,
        out: &mut Block,
    ) -> Vec<&'a Path> {
        let mut allowed: Vec<&Path> = Vec::new();
        for &path in paths {
            let why = match self.guard.refusal(path, kind) {
                Some(why) => why,
                None if fs::symlink_metadata(path).is_err() => "it is gone",
                None => {
                    allowed.push(path);
                    continue;
                }
            };
            self.kept(path, why, outcome, out);
        }
        if allowed.is_empty() {
            return allowed;
        }
        let trashed = bin::trash(self.guard.home(), name, &allowed);
        if let Some(error) = trashed.error {
            out.say(&format!("  {} {error}", self.paint.red("failed:")));
            outcome.failed(error);
        }

        if let Some(left) = trashed.left {
            out.say(&format!(
                "  {} {} {} still in {}",
                self.paint.red("left:"),
                left.files,
                if left.files == 1 {
                    "file is"
                } else {
                    "files are"
                },
                ui::short(&left.bundle, self.guard.home())
            ));
            outcome.left(left);
        }
        trashed.moved
    }

    fn describe_targets(&self, targets: &[Target], out: &mut Block) {
        if targets.len() == 1 {
            return;
        }
        let listed: Vec<&Target> = targets
            .iter()
            .filter(|target| target.size.allocated >= LISTED_MIN_BYTES)
            .take(LISTED_TARGETS)
            .collect();
        for target in &listed {
            let parts = match target.parts.len() {
                0 => String::new(),
                count => self
                    .paint
                    .dim(&format!(" ({count} items no recent build used)")),
            };
            out.say(&format!(
                "      {}  {}{parts}",
                self.paint.size(target.size),
                ui::short(&target.path, self.guard.home())
            ));
        }
        let rest = targets.len() - listed.len();
        if rest > 0 && !listed.is_empty() {
            out.say(&format!("      and {rest} more"));
        }
    }

    /// Only a forced plan has these, and the user must see what the force takes.
    fn describe_secrets(&self, plan: &Plan, out: &mut Block) {
        let Work::Trash(targets) = &plan.work else {
            return;
        };
        for target in targets.iter().filter(|target| target.secret.is_some()) {
            let place = ui::short(&target.path, self.guard.home());
            let warning = self.paint.red("holds a key or secret");
            out.say(&format!("      {place} {warning}"));
        }
    }

    fn describe_worktrees(&self, worktrees: &[(Worktree, Size)], out: &mut Block) {
        for (worktree, size) in worktrees {
            let landed = match worktree.landed {
                Landed::Merged => "merged",
                Landed::Squashed => "squashed",
            };
            let caution = match worktree.caution {
                None => String::new(),
                Some(Caution::Changes) => self.paint.red(" has changes"),
                Some(Caution::Secrets) => self.paint.red(" has an ignored key or secret"),
            };
            out.say(&format!(
                "      {}  {} {}{caution}",
                self.paint.size(*size),
                ui::short(&worktree.path, self.guard.home()),
                self.paint.dim(&format!("({landed} {})", worktree.branch))
            ));
        }
    }

    /// Says what a step matched and left alone, so a refusal is never silent.
    fn describe_kept(&self, step: &Step, kept: &[Kept], out: &mut Block) {
        for kept in kept.iter().take(LISTED_TARGETS) {
            out.say(&format!(
                "  {} {} {}: {}",
                self.paint.dim("kept"),
                self.paint.bold(&step.name),
                ui::short(&kept.path, self.guard.home()),
                self.paint.dim(&kept.why)
            ));
        }
        if kept.len() > LISTED_TARGETS {
            let rest = kept.len() - LISTED_TARGETS;
            out.say(&format!("  {} and {rest} more", self.paint.dim("kept")));
        }
    }

    fn skipped(&self, step: &Step, why: &str, out: &mut Block) {
        let skipped = self.paint.dim("skipped");
        out.say(&format!(
            "  {skipped} {}: {}",
            self.paint.bold(&step.name),
            self.paint.dim(why)
        ));
    }

    /// Prints what a plan would do, for a dry run.
    fn show(&self, plan: &Plan, out: &mut Block) {
        let step = &plan.step;
        self.describe_kept(step, &plan.kept, out);
        match &plan.work {
            Work::Nothing => return,
            Work::Skipped(why) => {
                self.skipped(step, why, out);
                return;
            }
            Work::Command(_) | Work::Trash(_) | Work::Worktrees(_) => {}
        }
        if let Some(note) = &step.note {
            out.say(&format!("  {}", self.paint.dim(note)));
        }
        match &plan.work {
            Work::Trash(targets) => {
                self.describe_targets(targets, out);
                self.describe_secrets(plan, out);
            }
            Work::Worktrees(worktrees) => self.describe_worktrees(worktrees, out),
            Work::Nothing | Work::Skipped(_) | Work::Command(_) => {}
        }
        let would = match step.consent {
            Consent::AlwaysAsk | Consent::Forced => "would need a tick to",
            Consent::Default | Consent::OptIn => "would",
        };
        out.say(&format!("  {} {}", self.paint.dim(would), self.what(plan)));
    }

    /**
     * Runs the plans and returns what each did. Steps that only move paths run at once, those
     * whose paths nest one in another in one thread, the inner ones first. Worktrees and commands
     * run after them one at a time, since a command such as `git cow cleanup` can touch the same
     * repositories as the worktrees step
     **/
    fn run(&self, plans: &[Plan]) -> Vec<Outcome> {
        let one = |plan: &Plan| {
            let mut out = Block::default();
            let outcome = self.execute(plan, &mut out);
            out.print();
            outcome
        };
        let (parallel, serial): (Vec<&Plan>, Vec<&Plan>) = plans
            .iter()
            .partition(|plan| matches!(plan.work, Work::Trash(_)));
        let paths: Vec<Vec<&Path>> = parallel.iter().map(|plan| plan.paths()).collect();
        let groups: Vec<Vec<&Plan>> = plan::nested(&paths)
            .into_iter()
            .map(|group| {
                group
                    .into_iter()
                    .filter_map(|index| parallel.get(index).copied())
                    .collect()
            })
            .collect();
        let mut outcomes: Vec<Outcome> = pool::map(&groups, pool::RUNNERS, |group| {
            group.iter().map(|plan| one(plan)).collect::<Vec<Outcome>>()
        })
        .into_iter()
        .flatten()
        .collect();
        outcomes.extend(serial.into_iter().map(one));
        outcomes.sort_by_key(|outcome| {
            plans
                .iter()
                .position(|plan| plan.step.name == outcome.name())
        });
        outcomes
    }

    /// Does what the plan says, after its check once more: an app can be opened between the
    /// plan and the run.
    fn execute(&self, plan: &Plan, out: &mut Block) -> Outcome {
        let step = &plan.step;
        let mut outcome = Outcome::new(&step.name);
        out.say(&format!("{} {}", self.paint.green("+"), self.what(plan)));
        if !plan::passes_check(step) {
            let why = step
                .skipped
                .as_deref()
                .unwrap_or("its check no longer passes");
            self.skipped(step, why, out);
            outcome.skipped(why.to_owned());
            return outcome;
        }
        match &plan.work {
            Work::Nothing | Work::Skipped(_) => {}
            Work::Command(command) => {
                outcome.ran(run_command(command, self.guard.home(), out, self.paint));
            }
            Work::Trash(targets) => self.trash_targets(step, targets, &mut outcome, out),
            Work::Worktrees(worktrees) => {
                self.trash_worktrees(step, worktrees, &mut outcome, out);
            }
        }
        outcome
    }

    fn trash_targets(
        &self,
        step: &Step,
        targets: &[Target],
        outcome: &mut Outcome,
        out: &mut Block,
    ) {
        let mut paths: Vec<&Path> = Vec::new();
        let mut going: Vec<&Target> = Vec::new();
        for target in targets {
            // A build that started after the plan may use what the plan took
            if cargo::is_target(&target.path) && cargo::is_building(&target.path) {
                self.kept(&target.path, "a build is running in it", outcome, out);
                continue;
            }
            if target.parts.is_empty() {
                paths.push(&target.path);
            } else {
                paths.extend(target.parts.iter().map(|part| &**part));
            }
            going.push(target);
        }
        let moved: HashSet<&Path> = self
            .trash(&step.name, &paths, Kind::Files, outcome, out)
            .into_iter()
            .collect();
        for moved in moved_targets(&going, &moved) {
            outcome.moved(moved);
        }
    }

    fn trash_worktrees(
        &self,
        step: &Step,
        worktrees: &[(Worktree, Size)],
        outcome: &mut Outcome,
        out: &mut Block,
    ) {
        // What the plan showed may go, anything new to lose since then keeps the worktree
        let mut ready: Vec<&Path> = Vec::new();
        for (worktree, _) in worktrees {
            let now = worktrees::caution(&worktree.path);
            if now.is_none() || now == worktree.caution {
                ready.push(&worktree.path);
            } else {
                self.kept(&worktree.path, "it changed since the plan", outcome, out);
            }
        }
        let moved = self.trash(&step.name, &ready, Kind::Worktree, outcome, out);
        for (worktree, size) in worktrees {
            if moved.contains(&&*worktree.path) {
                outcome.moved(Moved {
                    path: worktree.path.clone(),
                    size: *size,
                    items: 1,
                    total: 1,
                });
            }
        }
        let mut repositories: Vec<&Path> = worktrees
            .iter()
            .map(|(worktree, _)| &*worktree.repository)
            .collect();
        repositories.sort_unstable();
        repositories.dedup();
        for repository in repositories {
            if !worktrees::prune(repository) {
                let place = ui::short(repository, self.guard.home());
                out.say(&format!(
                    "  {} git worktree prune in {place}",
                    self.paint.red("failed:")
                ));
                outcome.failed(format!("git worktree prune in {place}"));
            }
        }
    }

    /// The dim lines under the checklist: what the steps with no work kept, and which steps
    /// had nothing to do or were skipped.
    fn footer(&self, idle: &[&Plan], quiet: &[String]) -> Vec<String> {
        let mut out = Block::default();
        for plan in idle {
            self.describe_kept(&plan.step, &plan.kept, &mut out);
        }
        let mut parts: Vec<String> = Vec::new();
        let nothing: Vec<&str> = idle
            .iter()
            .filter(|plan| plan.work == Work::Nothing)
            .map(|plan| plan.step.name.as_str())
            .chain(quiet.iter().map(String::as_str))
            .collect();
        if !nothing.is_empty() {
            parts.push(format!("nothing to do: {}", nothing.join(", ")));
        }
        let skipped: Vec<String> = idle
            .iter()
            .filter_map(|plan| match &plan.work {
                Work::Skipped(why) => Some(format!("{} ({why})", plan.step.name)),
                Work::Nothing | Work::Command(_) | Work::Trash(_) | Work::Worktrees(_) => None,
            })
            .collect();
        if !skipped.is_empty() {
            parts.push(format!("skipped: {}", skipped.join(", ")));
        }
        if !parts.is_empty() {
            out.say(&self.paint.dim(&parts.join("  ")));
        }
        out.lines()
    }

    /// The plans to run: with --yes every one that needs no question, and the ones ticked in
    /// the checklist. `None` when the user quits it.
    fn choose<'a>(
        &self,
        plans: &'a [Plan],
        quiet: &[String],
        ask: impl FnOnce(&[Row], &[String]) -> Option<Vec<usize>>,
    ) -> Option<Vec<&'a Plan>> {
        let (work, idle): (Vec<&Plan>, Vec<&Plan>) = plans.iter().partition(|plan| plan.has_work());
        let footer = self.footer(&idle, quiet);
        let (mut taken, asked): (Vec<&Plan>, Vec<&Plan>) = match self.mode {
            Mode::Yes => work
                .into_iter()
                .partition(|plan| matches!(plan.step.consent, Consent::Default | Consent::OptIn)),
            Mode::Ask | Mode::DryRun => (Vec::new(), work),
        };
        if asked.is_empty() {
            for line in &footer {
                ui::say(line);
            }
        } else {
            if !taken.is_empty() {
                ui::say(&format!(
                    "{} run with --yes, tick the ones that ask first:",
                    match taken.len() {
                        1 => "1 step".to_owned(),
                        many => format!("{many} steps"),
                    }
                ));
            }
            let width = asked.iter().map(|plan| plan.step.name.len()).max();
            let shared = asked
                .iter()
                .any(|plan| plan.size().is_some_and(Size::is_mostly_shared));
            let rows: Vec<Row> = asked
                .iter()
                .map(|plan| self.row(plan, width.unwrap_or(0), shared))
                .collect();
            let picked = ask(&rows, &footer)?;
            taken.extend(
                picked
                    .into_iter()
                    .filter_map(|index| asked.get(index).copied()),
            );
        }
        // Back in the order of the plans, the largest first
        taken.sort_by_key(|taken| plans.iter().position(|plan| ptr::eq(plan, *taken)));
        if taken.is_empty() {
            ui::say("  nothing to clean");
        }
        Some(taken)
    }

    /// The line on what the picked plans take, such as `taking 3.1G from 2 steps and 1 command`.
    /// Sizes count once where plans nest, see [`plan::without_nested`].
    fn taking(&self, taken: &[Plan]) -> String {
        let sizes: Vec<Size> = taken.iter().filter_map(Plan::size).collect();
        let commands = taken.len() - sizes.len();
        let mut parts: Vec<String> = Vec::new();
        match sizes.len() {
            0 => {}
            1 => parts.push(format!(
                "{} from 1 step",
                self.paint.size(sizes.into_iter().sum())
            )),
            many => parts.push(format!(
                "{} from {many} steps",
                self.paint.size(sizes.into_iter().sum())
            )),
        }
        match commands {
            0 => {}
            1 => parts.push("1 command".to_owned()),
            many => parts.push(format!("{many} commands")),
        }
        format!("{} {}", self.paint.bold("taking"), parts.join(" and "))
    }
}

/// The targets with at least one path in `moved`, each with how many of its paths went.
fn moved_targets(targets: &[&Target], moved: &HashSet<&Path>) -> Vec<Moved> {
    let mut found: Vec<Moved> = Vec::new();
    for target in targets {
        let (items, total) = if target.parts.is_empty() {
            (usize::from(moved.contains(&*target.path)), 1)
        } else {
            let items = target
                .parts
                .iter()
                .filter(|part| moved.contains(&***part))
                .count();
            (items, target.parts.len())
        };
        if items > 0 {
            found.push(Moved {
                path: target.path.clone(),
                size: target.size,
                items,
                total,
            });
        }
    }
    found
}

/// Runs a command with its output held back for the block of its step, and reads the free space
/// of the volume that holds `home` around it.
fn run_command(command: &str, home: &Path, out: &mut Block, paint: Paint) -> Ran {
    run_in("sh", command, home, out, paint)
}

/// [`run_command`] with the shell to run it in, so a test can name one that cannot start.
fn run_in(shell: &str, command: &str, home: &Path, out: &mut Block, paint: Paint) -> Ran {
    let before = volume::free_bytes(home);
    let output = Command::new(shell)
        .args(["-c", command])
        .stdin(Stdio::null())
        .output();
    let status = match output {
        Ok(output) => {
            let printed = String::from_utf8_lossy(&output.stdout);
            let errors = String::from_utf8_lossy(&output.stderr);
            for line in printed.lines().chain(errors.lines()) {
                out.say(&format!("      {}", paint.dim(line)));
            }
            if output.status.success() {
                Status::Succeeded
            } else {
                Status::Failed(output.status.to_string())
            }
        }
        Err(error) => Status::NotStarted(error.to_string()),
    };
    match &status {
        Status::Succeeded => {}
        Status::Failed(why) | Status::NotStarted(why) => {
            out.say(&format!("  {} {command} ({why})", paint.red("failed:")));
        }
    }
    // A command that never started changed nothing, so it has no change to show
    let free = match status {
        Status::NotStarted(_) => None,
        Status::Succeeded | Status::Failed(_) => before.zip(volume::free_bytes(home)),
    };
    Ran {
        command: command.to_owned(),
        status,
        free,
    }
}

/// Empties the Trash, and says whether it worked.
fn empty_trash(home: &Path, paint: Paint) -> bool {
    let emptied = bin::empty(home);
    if let Err(error) = &emptied {
        ui::say(&format!(
            "  {} could not empty the Trash: {error}",
            paint.red("failed:")
        ));
    }
    emptied.is_ok()
}

fn list(steps: &[Step], guard: &Guard, paint: Paint) {
    ui::say(&paint.title("Steps"));
    for step in steps {
        let group = step.group.as_deref().unwrap_or("-");
        let consent = match step.consent {
            Consent::Default => "",
            Consent::AlwaysAsk => "  always asks",
            Consent::OptIn => "  opt-in",
            Consent::Forced => "  only with --force",
        };
        ui::say(&format!(
            "{:<20} {:<12}{}",
            paint.bold(&step.name),
            group,
            paint.dim(consent)
        ));
    }

    ui::say(&format!("\n{}", paint.title("Protected")));
    for folder in guard.protected() {
        let yours = paint.dim("  from your steps file");
        ui::say(&format!("{}{yours}", ui::short(folder, guard.home())));
    }
    for folder in guard::PERSONAL {
        ui::say(&format!("~/{folder}"));
    }
    for folder in guard.user_dirs() {
        let read = paint.dim("  from user-dirs.dirs");
        ui::say(&format!("{}{read}", ui::short(folder, guard.home())));
    }
    let trash = ui::short(&bin::folder(guard.home()), guard.home());
    ui::say(&format!(
        "{trash}{}",
        paint.dim("  only --empty-trash empties it")
    ));
    ui::say(&paint.dim("and the home folder, each top-level folder of it, and every git checkout"));
}

/// The entries `du` measures, and the folders among them on another filesystem than the folder
/// that holds them.
fn du_entries(depth: Depth, paths: &[PathBuf], paint: Paint) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut listed: Vec<PathBuf> = Vec::new();
    let mut mounts: Vec<PathBuf> = Vec::new();
    for path in paths {
        if fs::symlink_metadata(path).is_err() {
            ui::note(&format!(
                "{} {}: no such file or folder",
                paint.red("skipped"),
                path.display()
            ));
            continue;
        }
        let entries: Vec<PathBuf> = match (fs::read_dir(path), size::device(path)) {
            (Ok(entries), Some(device)) if depth == Depth::Entries => {
                let (inside, other): (Vec<PathBuf>, Vec<PathBuf>) = entries
                    .flatten()
                    .map(|entry| entry.path())
                    .partition(|entry| {
                        !fs::symlink_metadata(entry)
                            .is_ok_and(|metadata| metadata.is_dir() && metadata.dev() != device)
                    });
                mounts.extend(other);
                inside
            }
            _ => vec![path.clone()],
        };
        listed.extend(entries);
    }

    (listed, mounts)
}

/// Lists the paths, or what is in them, largest first by what removing each one frees.
fn du(depth: Depth, shown: Rows, paths: &[PathBuf], home: &Path, paint: Paint) {
    let mut rows: Vec<(String, Size, Option<SystemTime>)> = Vec::new();
    let mut total = Tally::default();
    let (listed, mut mounts) = du_entries(depth, paths, paint);
    let label = |entry: &Path| ui::short(entry, home);
    let spinner = Spinner::start(
        listed.iter().map(|entry| label(entry)).collect(),
        "entries",
        paint,
    );
    for entry in listed {
        let tally = Tally::of(&entry);
        spinner.done(&label(&entry));
        let name = match (depth, entry.file_name()) {
            (Depth::Entries, Some(name)) if paths.len() == 1 => name.to_string_lossy().into_owned(),
            _ => ui::short(&entry, home),
        };
        let name = if entry.is_dir() && !entry.is_symlink() {
            format!("{name}/")
        } else {
            name
        };
        rows.push((name, tally.size(), tally.newest()));
        mounts.extend(tally.mounts().iter().cloned());
        total.merge(tally);
    }
    spinner.finish();
    mounts.sort();

    rows.sort_by(|(a_name, a, _), (b_name, b, _)| {
        let key = |size: &Size| (size.frees, size.unique, size.allocated);
        key(b).cmp(&key(a)).then_with(|| a_name.cmp(b_name))
    });

    let header = format!(
        "{:>7} {:>7} {:>7}  {:<10}",
        "du", "real", "frees", "modified"
    );
    ui::say(&paint.dim(&header));
    let line = |name: &str, size: Size, modified: Option<SystemTime>| {
        let allocated = paint.dim(&format!("{:>7}", Human(size.allocated)));
        let unique = format!("{:>7}", Human(size.unique));
        let frees = paint.yellow(&format!("{:>7}", Human(size.frees)));
        let modified = paint.dim(&format!("{:<10}", ui::date(modified)));
        ui::say(&format!("{allocated} {unique} {frees}  {modified}  {name}"));
    };
    let is_small = |size: &Size| shown == Rows::Large && size.allocated < LISTED_MIN_BYTES;
    let small: Vec<&(String, Size, Option<SystemTime>)> =
        rows.iter().filter(|(_, size, _)| is_small(size)).collect();
    // One small entry reads better as itself
    let is_folded = small.len() > 1;
    for (name, size, modified) in &rows {
        if !(is_folded && is_small(size)) {
            line(name, *size, *modified);
        }
    }
    if is_folded {
        let name = paint.dim(&format!("{} entries under 1M, -a lists them", small.len()));
        let size = small.iter().map(|(_, size, _)| *size).sum();
        let modified = small.iter().filter_map(|(_, _, modified)| *modified).max();
        line(&name, size, modified);
    }
    for mount in &mounts {
        // Named as the rows are, by file name when it is an entry of the one folder listed
        let name = match (paths, mount.file_name()) {
            ([only], Some(name)) if depth == Depth::Entries && mount.parent() == Some(only) => {
                name.to_string_lossy().into_owned()
            }
            _ => ui::short(mount, home),
        };
        ui::say(&paint.dim(&format!(
            "{:>7} {:>7} {:>7}  {:<10}  {name}/  another filesystem, not walked",
            "-", "-", "-", ""
        )));
    }
    if rows.len() > 1 {
        line(&paint.bold("total"), total.size(), total.newest());
    }
    ui::say(&paint.dim(&format!("free space: {}", free_text(home))));
    say_held(home, paint);
}

/// Says what the guard and each step make of one path.
fn why(path: &Path, steps: &[Step], guard: &Guard, paint: Paint) {
    // Made absolute without resolving it: a symlink is judged as the link it is
    let path = match env::current_dir() {
        Ok(here) if path.is_relative() => here.join(path),
        _ => path.to_path_buf(),
    };
    if fs::symlink_metadata(&path).is_err() {
        ui::say(&format!("{}: no such file or folder", path.display()));
        return;
    }
    let size = paint.size(size::measure(&path));
    ui::say(&format!("{size}  {}", ui::short(&path, guard.home())));
    match guard.refusal(&path, Kind::Files) {
        Some(reason) => ui::say(&format!("  {} {reason}", paint.red("stays:"))),
        None => ui::say(&format!("  {} no rule protects it", paint.green("may go:"))),
    }
    let mut claimed = false;
    for step in steps {
        if let Some(how) = plan::claims(step, &path, guard.home()) {
            claimed = true;
            ui::say(&format!("  {} {how}", paint.bold(&step.name)));
        }
    }
    if !claimed {
        ui::say(&paint.dim("  no step with paths or cargo_targets reaches it"));
    }
}

/// How early a step is planned: walks over many folders first, commands last.
fn walk_rank(action: &Action) -> u8 {
    match action {
        Action::Worktrees { .. } | Action::Cargo { .. } => 0,
        Action::Toolchains { .. } => 1,
        Action::Trash { age: Some(_), .. } => 2,
        Action::Trash { age: None, .. } => 3,
        Action::Run(_) => 4,
    }
}

/// Prints what each plan would do, and changes nothing.
fn dry_run(plans: &[Plan], session: &Session) {
    let (home, paint) = (session.guard.home(), session.paint);
    ui::say(&format!("\n{}", paint.title("Reclaiming")));
    if plans.is_empty() {
        ui::say("  nothing to clean");
    }
    for plan in plans {
        let mut out = Block::default();
        session.show(plan, &mut out);
        out.print();
    }
    ui::say("");
    let note = paint.dim("Dry run, nothing changed.");
    ui::say(&format!(
        "{} {}. {note}",
        paint.bold("free space:"),
        paint.green(&free_text(home))
    ));
    say_held(home, paint);
}

fn clean(request: &Clean, steps: Vec<Step>, session: &Session) -> Result<()> {
    let mut steps = select(
        steps,
        &request.names,
        request.care == Care::Force,
        Os::current(),
    )?;
    if let Some(days) = request.days {
        for step in &mut steps {
            match &mut step.action {
                Action::Trash { age: Some(age), .. } => age.days = days,
                Action::Cargo { days: age, .. } => *age = days,
                Action::Trash { age: None, .. }
                | Action::Run(_)
                | Action::Worktrees { .. }
                | Action::Toolchains { .. } => {}
            }
        }
    }
    let paint = session.paint;
    let home = session.guard.home();
    let before = volume::free_bytes(home);
    let now = SystemTime::now();

    let names = steps.iter().map(|step| step.name.clone()).collect();
    let spinner = Spinner::start(names, "steps", paint);
    // The long walks start first, so none of them waits behind a quick step for a thread
    let mut order: Vec<(usize, &Step)> = steps.iter().enumerate().collect();
    order.sort_by_key(|(_, step)| walk_rank(&step.action));
    let mut planned = pool::map(&order, pool::planners(), |&(index, step)| {
        let plan = plan::plan(step, &session.guard, now, request.care);
        spinner.done(&step.name);
        (index, plan)
    });
    spinner.finish();
    planned.sort_by_key(|(index, _)| *index);
    let planned = planned.into_iter().map(|(_, plan)| plan);

    // Steps with nothing at all are only named, in the footer of the checklist
    let mut quiet: Vec<String> = Vec::new();
    let mut plans: Vec<Plan> = Vec::new();
    for (step, plan) in steps.iter().zip(planned) {
        match plan {
            Some(plan) => plans.push(plan),
            None => quiet.push(step.name.clone()),
        }
    }
    // Largest first, commands last since their effect is not known ahead
    plans.retain(|plan| plan.size().is_none_or(|size| size.allocated >= request.min));
    plans.sort_by_key(|plan| {
        let frees = plan.size().map(|size| size.frees);
        (frees.is_none(), Reverse(frees))
    });

    if session.mode == Mode::DryRun {
        dry_run(&plans, session);
        return Ok(());
    }

    ui::say(&format!("\n{}", paint.title("Reclaim")));
    let ask = |rows: &[Row], footer: &[String]| pick::pick(rows, footer, &session.answers, paint);
    let Some(taken) = session.choose(&plans, &quiet, ask) else {
        ui::say("Quit, nothing changed.");
        return Ok(());
    };
    let unticked: Vec<&Plan> = plans
        .iter()
        .filter(|plan| plan.has_work() && !taken.iter().any(|taken| ptr::eq(*taken, *plan)))
        .collect();
    let idle: Vec<&Plan> = plans.iter().filter(|plan| !plan.has_work()).collect();
    let taken: Vec<Plan> = taken.into_iter().cloned().collect();
    if !taken.is_empty() {
        let mut counted = taken.clone();
        plan::without_nested(&mut counted);
        ui::say(&session.taking(&counted));
    }
    let mut outcomes = session.run(&taken);
    report::count_once(&mut outcomes, &taken);
    let unticked = report::still_unticked(&unticked, &outcomes, &taken);

    // Always a question: the Trash also holds what the user put there
    let mut emptying = Emptying::NotAsked;
    if request.trash == Trash::Empty {
        let items = bin::items(home);
        let what = format!("empty the Trash for good, all {items} items in it");
        emptying = if ui::confirm(&what, &session.answers, paint) && empty_trash(home, paint) {
            Emptying::Done
        } else {
            Emptying::NotDone
        };
    }

    let report = Report {
        taken: &taken,
        outcomes: &outcomes,
        unticked: &unticked,
        idle: &idle,
        quiet: &quiet,
        trash: bin::size(home),
        trash_folder: &bin::folder(home),
        headless: bin::is_headless(),
        emptying,
        free: (before, volume::free_bytes(home)),
    };
    ui::say("");
    for line in report::render(&report, home, paint) {
        ui::say(&line);
    }
    say_held(home, paint);
    Ok(())
}

fn run() -> Result<()> {
    let request = parse_args(env::args().skip(1))?;
    let color = if io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none() {
        Color::On
    } else {
        Color::Off
    };
    let paint = Paint(color);
    // Neither needs a home folder, so both work as root and in a sandbox
    match request {
        Request::Help => {
            ui::say(USAGE);
            return Ok(());
        }
        Request::Version => {
            ui::say(concat!("reclaim ", env!("CARGO_PKG_VERSION")));
            return Ok(());
        }
        Request::List | Request::Du(..) | Request::Why(_) | Request::Clean(_) => {}
    }

    // SAFETY: geteuid has no preconditions and cannot fail
    let user = unsafe { libc::geteuid() };
    if user == 0 {
        bail!("refusing to run as root, reclaim only cleans a home folder");
    }
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .context("HOME is not set to an absolute path")?;
    let home = home.canonicalize().context("HOME does not exist")?;
    // The root, a first-level folder or one user's folder: a HOME of / or /Users is a mistake
    if home.components().count() < 3 {
        bail!(
            "HOME is {}, which is not a user's home folder",
            home.display()
        );
    }
    let xdg = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let config = config::load(&config::user_file(&home, xdg.as_deref()))?;
    let here = env::current_dir()
        .ok()
        .and_then(|here| here.canonicalize().ok());
    let guard = Guard::new(home, here)
        .with_user_dirs(xdg.as_deref())
        .protecting(&config.protect);
    let here: Vec<Step> = config
        .steps
        .iter()
        .filter(|step| step.runs_on(Os::current()))
        .cloned()
        .collect();

    match request {
        Request::Help | Request::Version => {}
        Request::List => list(&here, &guard, paint),
        Request::Du(depth, rows, paths) => du(depth, rows, &paths, guard.home(), paint),
        Request::Why(path) => why(&path, &here, &guard, paint),
        Request::Clean(request) => {
            let session = Session {
                mode: request.mode,
                // Answers from a file would give consent no one typed, so only a test build reads one
                answers: ui::Answers::new(
                    env::var_os("RECLAIM_TTY")
                        .filter(|_| cfg!(debug_assertions))
                        .map_or_else(|| PathBuf::from("/dev/tty"), PathBuf::from),
                ),
                guard,
                paint,
            };
            clean(&request, config.steps, &session)?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            ui::note(&format!("error: {error:#}"));
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Mutex, thread, time::Duration};

    use super::*;

    fn step(name: &str, group: Option<&str>, consent: Consent) -> Step {
        Step {
            name: name.to_owned(),
            group: group.map(str::to_owned),
            needs: None,
            check: None,
            skipped: None,
            action: Action::Run("true".to_owned()),
            consent,
            note: None,
            os: None,
        }
    }

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    fn names(steps: &[Step]) -> Vec<&str> {
        steps.iter().map(|step| step.name.as_str()).collect()
    }

    #[test]
    fn asking_is_the_default_mode() {
        let Request::Clean(clean) = parse_args(args("")).unwrap() else {
            panic!("expected a clean request");
        };
        assert_eq!(clean.mode, Mode::Ask);
        assert_eq!(clean.trash, Trash::Keep);
        assert_eq!(clean.min, 0);
    }

    #[test]
    fn options_and_names_are_parsed() {
        let Request::Clean(clean) =
            parse_args(args("-n --min 1G --empty-trash caches uv")).unwrap()
        else {
            panic!("expected a clean request");
        };
        assert_eq!(clean.mode, Mode::DryRun);
        assert_eq!(clean.trash, Trash::Empty);
        assert_eq!(clean.min, 1024 * 1024 * 1024);
        assert_eq!(clean.names, ["caches", "uv"]);
        assert!(parse_args(args("--bogus")).is_err());
        assert!(parse_args(args("--min")).is_err());
        assert!(parse_args(args("--min big")).is_err());
    }

    #[test]
    fn a_dry_run_and_yes_cannot_go_together() {
        for text in ["-n -y", "--yes --dry-run", "-y caches -n"] {
            let error = parse_args(args(text)).unwrap_err();
            assert_eq!(error.to_string(), "use one of -n and --yes", "{text}");
        }
        let Request::Clean(clean) = parse_args(args("-y")).unwrap() else {
            panic!("expected a clean request");
        };
        assert_eq!(clean.mode, Mode::Yes);
    }

    #[test]
    fn steps_that_run_at_once_print_one_block_each() {
        let sink: Mutex<Vec<u8>> = Mutex::new(Vec::new());
        let steps: Vec<u64> = (0..8).collect();
        pool::map(&steps, pool::RUNNERS, |step| {
            let mut out = Block::default();
            for line in 0..5 {
                out.say(&format!("step {step} line {line}"));
                thread::sleep(Duration::from_millis(1 + (step + line) % 3));
            }
            out.write_to(&mut *sink.lock().unwrap()).unwrap();
        });
        let printed = String::from_utf8(sink.into_inner().unwrap()).unwrap();
        let lines: Vec<&str> = printed.lines().collect();
        assert_eq!(lines.len(), 40, "{printed}");
        for block in lines.chunks(5) {
            let step = block[0].split(' ').nth(1).unwrap();
            for (line, text) in block.iter().enumerate() {
                assert_eq!(*text, format!("step {step} line {line}"), "{printed}");
            }
        }
    }

    fn session(mode: Mode) -> Session {
        Session {
            mode,
            guard: Guard::new(PathBuf::from("/Users/someone"), None),
            answers: ui::Answers::new(PathBuf::from("/nonexistent/tty")),
            paint: Paint(Color::Off),
        }
    }

    fn command_plans() -> Vec<Plan> {
        [
            ("uv", Consent::Default),
            ("templates", Consent::OptIn),
            ("sessions", Consent::AlwaysAsk),
            ("hf-cache", Consent::Forced),
        ]
        .into_iter()
        .map(|(name, consent)| Plan {
            step: step(name, None, consent),
            work: Work::Command("true".to_owned()),
            kept: Vec::new(),
        })
        .collect()
    }

    fn plan_names(plans: &[&Plan]) -> Vec<String> {
        plans.iter().map(|plan| plan.step.name.clone()).collect()
    }

    #[test]
    fn yes_takes_only_the_steps_that_need_no_tick() {
        let plans = command_plans();
        let mut asked: Vec<String> = Vec::new();
        let taken = session(Mode::Yes)
            .choose(&plans, &[], |rows, _| {
                asked = rows.iter().map(|row| row.line.clone()).collect();
                Some(Vec::new())
            })
            .unwrap();
        assert_eq!(plan_names(&taken), ["uv", "templates"]);
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked[0].contains("sessions"), "{asked:?}");
        assert!(
            asked[1].contains("hf-cache") && asked[1].contains("forced"),
            "{asked:?}"
        );

        let taken = session(Mode::Yes)
            .choose(&plans, &[], |_, _| Some(vec![1]))
            .unwrap();
        assert_eq!(plan_names(&taken), ["uv", "templates", "hf-cache"]);
    }

    #[test]
    fn yes_with_nothing_to_tick_asks_nothing() {
        let plans = command_plans();
        let taken = session(Mode::Yes)
            .choose(&plans[..2], &[], |_, _| {
                panic!("asked with nothing to tick")
            })
            .unwrap();
        assert_eq!(plan_names(&taken), ["uv", "templates"]);
    }

    #[test]
    fn asking_lists_every_step_and_quitting_takes_nothing() {
        let plans = command_plans();
        let mut asked = 0;
        let taken = session(Mode::Ask).choose(&plans, &[], |rows, _| {
            asked = rows.len();
            None
        });
        assert_eq!(asked, 4);
        assert!(
            taken.is_none(),
            "quitting took {:?}",
            taken.map(|taken| plan_names(&taken))
        );
        let taken = session(Mode::Ask)
            .choose(&plans, &[], |_, _| Some(Vec::new()))
            .unwrap();
        assert!(taken.is_empty(), "nothing ticked took a step");
    }

    #[test]
    fn the_taking_line_counts_nested_plans_once() {
        let size = |bytes: u64| Size {
            allocated: bytes,
            unique: bytes,
            frees: bytes,
        };
        let target = |path: &str, bytes: u64| Target {
            path: PathBuf::from(path),
            size: size(bytes),
            secret: None,
            parts: Vec::new(),
        };
        let mut taken = vec![
            Plan {
                step: step("claude-jobs", None, Consent::Default),
                work: Work::Trash(vec![target("/h/.claude/jobs/a", 3 * 1024 * 1024)]),
                kept: Vec::new(),
            },
            Plan {
                step: step("claude-job-tmp", None, Consent::Default),
                work: Work::Trash(vec![target("/h/.claude/jobs/a/tmp", 2 * 1024 * 1024)]),
                kept: Vec::new(),
            },
            command_plans().swap_remove(0),
        ];
        let session = session(Mode::Ask);
        assert_eq!(
            session.taking(&taken),
            "taking 5.0M from 2 steps and 1 command",
            "the plans as measured count the inner files twice"
        );
        plan::without_nested(&mut taken);
        assert_eq!(
            session.taking(&taken),
            "taking 3.0M from 2 steps and 1 command"
        );
    }

    #[test]
    fn a_command_that_cannot_start_shows_no_change_of_free_space() {
        let home = env::temp_dir();
        let paint = Paint(Color::Off);
        let mut out = Block::default();
        let ran = run_in("/nonexistent/sh", "true", &home, &mut out, paint);
        assert!(matches!(ran.status, Status::NotStarted(_)), "{ran:?}");
        assert_eq!(ran.free, None, "it never ran");
        assert!(
            out.lines().iter().any(|line| line.contains("failed: true")),
            "the failure is printed"
        );

        let mut out = Block::default();
        let ran = run_in("sh", "exit 3", &home, &mut out, paint);
        assert_eq!(ran.status, Status::Failed("exit status: 3".to_owned()));
        assert!(
            ran.free.is_some(),
            "a command that ran has a change: {ran:?}"
        );
        let ran = run_command("true", &home, &mut Block::default(), paint);
        assert_eq!(ran.status, Status::Succeeded);
    }

    #[test]
    fn a_moved_target_counts_the_paths_that_went() {
        let size = Size {
            allocated: 3,
            unique: 3,
            frees: 3,
        };
        let whole = Target {
            path: PathBuf::from("/h/a"),
            size,
            secret: None,
            parts: Vec::new(),
        };
        let parts = Target {
            path: PathBuf::from("/h/target"),
            size,
            secret: None,
            parts: vec![PathBuf::from("/h/target/1"), PathBuf::from("/h/target/2")],
        };
        let missed = Target {
            path: PathBuf::from("/h/b"),
            ..whole.clone()
        };
        let moved: HashSet<&Path> = [Path::new("/h/a"), Path::new("/h/target/2")]
            .into_iter()
            .collect();
        let found = moved_targets(&[&whole, &parts, &missed], &moved);
        let counts: Vec<(&Path, usize, usize)> = found
            .iter()
            .map(|moved| (&*moved.path, moved.items, moved.total))
            .collect();
        assert_eq!(
            counts,
            [(Path::new("/h/a"), 1, 1), (Path::new("/h/target"), 1, 2)]
        );
    }

    #[test]
    fn du_and_why_take_their_own_arguments() {
        let Request::Du(depth, rows, paths) = parse_args(args("du -s -a x y")).unwrap() else {
            panic!("expected a du request");
        };
        assert_eq!((depth, rows), (Depth::Summary, Rows::All));
        assert_eq!(paths, [PathBuf::from("x"), PathBuf::from("y")]);
        let Request::Why(path) = parse_args(args("why x")).unwrap() else {
            panic!("expected a why request");
        };
        assert_eq!(path, PathBuf::from("x"));
        assert!(parse_args(args("why")).is_err(), "why needs a path");
    }

    #[test]
    fn opt_in_steps_run_only_when_named() {
        let steps = vec![
            step("uv", Some("caches"), Consent::Default),
            step("templates", None, Consent::OptIn),
            step("npm", Some("caches"), Consent::AlwaysAsk),
        ];
        assert_eq!(
            names(&select(steps.clone(), &[], false, Os::Macos).unwrap()),
            ["uv", "npm"]
        );
        assert_eq!(
            names(&select(steps.clone(), &args("templates"), false, Os::Macos).unwrap()),
            ["templates"]
        );
        assert_eq!(
            names(&select(steps.clone(), &args("caches"), false, Os::Macos).unwrap()),
            ["uv", "npm"]
        );
        assert!(select(steps, &args("nope"), false, Os::Macos).is_err());
    }

    #[test]
    fn a_forced_step_runs_only_when_named_with_force() {
        let steps = vec![
            step("uv", Some("caches"), Consent::Default),
            step("hf-cache", Some("models"), Consent::Forced),
        ];
        assert_eq!(
            names(&select(steps.clone(), &[], true, Os::Macos).unwrap()),
            ["uv"]
        );
        assert!(select(steps.clone(), &args("hf-cache"), false, Os::Macos).is_err());
        assert_eq!(
            names(&select(steps.clone(), &args("models"), false, Os::Macos).unwrap()),
            Vec::<&str>::new()
        );
        assert_eq!(
            names(&select(steps, &args("hf-cache"), true, Os::Macos).unwrap()),
            ["hf-cache"]
        );
    }

    #[test]
    fn a_step_of_another_system_is_hidden_and_naming_it_is_an_error() {
        let mac = |name: &str, group: Option<&str>| Step {
            os: Some(Os::Macos),
            ..step(name, group, Consent::Default)
        };
        let steps = vec![
            step("uv", Some("caches"), Consent::Default),
            mac("library-caches", Some("caches")),
            mac("xcode-derived-data", Some("xcode")),
            mac("simulator-data", None),
        ];
        assert_eq!(
            names(&select(steps.clone(), &[], false, Os::Linux).unwrap()),
            ["uv"]
        );
        assert_eq!(
            names(&select(steps.clone(), &args("caches"), false, Os::Linux).unwrap()),
            ["uv"],
            "a group keeps the steps of this system"
        );
        for name in ["library-caches", "xcode", "simulator-data"] {
            let error = select(steps.clone(), &args(name), false, Os::Linux).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("{name} runs only on macOS, see reclaim --list")
            );
        }
        assert_eq!(
            names(&select(steps, &args("xcode"), false, Os::Macos).unwrap()),
            ["xcode-derived-data"]
        );
    }
}
