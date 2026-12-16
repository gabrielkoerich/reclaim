//! Finds and frees disk space on a developer machine.

mod bin;
mod cargo;
mod config;
mod guard;
mod plan;
mod rustup;
mod secrets;
mod size;
mod ui;
mod volume;
mod worktrees;

use std::{
    cmp::Reverse,
    env, fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    thread,
    time::SystemTime,
};

use anyhow::{Context, Result, bail};

use crate::{
    config::{Action, Consent, Step},
    guard::{Guard, Kind},
    plan::{Care, Kept, Plan, Target, Work},
    size::{Human, Size, Tally},
    ui::{Color, Paint, Spinner},
    worktrees::{Caution, Landed},
};

const USAGE: &str = "\
usage: reclaim [-n | --yes] [--force] [--min SIZE] [--days N] [--empty-trash] [name ...]
       reclaim du [-s] [-a] [path ...]
       reclaim why path
       reclaim --list

Asks before each step. Files go to the Trash.

  -n, --dry-run   print the plan and change nothing
  -y, --yes       do every step without asking, except the always-ask and forced ones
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

/// The steps to run: the named ones, or every step that is not opt-in. A forced step also
/// needs `--force`, and naming it without that is an error.
fn select(steps: Vec<Step>, names: &[String], forced: bool) -> Result<Vec<Step>> {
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
    tty: PathBuf,
    paint: Paint,
}

impl Session {
    /// Says whether to do a step: never on a dry run, on a yes answer when asking.
    fn agree(&self, consent: Consent, what: &str) -> bool {
        match (self.mode, consent) {
            (Mode::DryRun, Consent::AlwaysAsk | Consent::Forced) => {
                ui::say(&format!("  {} ask to {what}", self.paint.dim("would")));
                false
            }
            (Mode::DryRun, _) => {
                ui::say(&format!("  {} {what}", self.paint.dim("would")));
                false
            }
            (Mode::Yes, Consent::Default | Consent::OptIn) => {
                ui::say(&format!("  {} {what}", self.paint.green("+")));
                true
            }
            (Mode::Ask, _) | (Mode::Yes, Consent::AlwaysAsk | Consent::Forced) => {
                ui::confirm(what, &self.tty, self.paint)
            }
        }
    }

    fn kept(&self, path: &Path, why: &str) {
        let kept = self.paint.red("kept");
        ui::say(&format!(
            "  {kept} {}: {why}",
            ui::short(path, self.guard.home())
        ));
    }

    /// Moves the paths the guard still allows to the Trash, for the step called `name`.
    fn trash(&self, name: &str, paths: &[&Path], kind: Kind) {
        let mut allowed: Vec<&Path> = Vec::new();
        for &path in paths {
            match self.guard.refusal(path, kind) {
                Some(why) => self.kept(path, why),
                None if fs::symlink_metadata(path).is_err() => self.kept(path, "it is gone"),
                None => allowed.push(path),
            }
        }
        if allowed.is_empty() {
            return;
        }
        if let Err(error) = bin::trash(self.guard.home(), name, &allowed) {
            ui::say(&format!("  {} {error}", self.paint.red("failed:")));
        }
    }

    fn describe_targets(&self, targets: &[Target]) {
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
            ui::say(&format!(
                "      {}  {}{parts}",
                self.paint.size(target.size),
                ui::short(&target.path, self.guard.home())
            ));
        }
        let rest = targets.len() - listed.len();
        if rest > 0 && !listed.is_empty() {
            ui::say(&format!("      and {rest} more"));
        }
    }

    /// Says what a step matched and left alone, so a refusal is never silent.
    fn describe_kept(&self, step: &Step, kept: &[Kept]) {
        for kept in kept.iter().take(LISTED_TARGETS) {
            ui::say(&format!(
                "  {} {} {}: {}",
                self.paint.dim("kept"),
                self.paint.bold(&step.name),
                ui::short(&kept.path, self.guard.home()),
                self.paint.dim(&kept.why)
            ));
        }
        if kept.len() > LISTED_TARGETS {
            let rest = kept.len() - LISTED_TARGETS;
            ui::say(&format!("  {} and {rest} more", self.paint.dim("kept")));
        }
    }

    fn skipped(&self, step: &Step, why: &str) {
        let skipped = self.paint.dim("skipped");
        ui::say(&format!(
            "  {skipped} {}: {}",
            self.paint.bold(&step.name),
            self.paint.dim(why)
        ));
    }

    /// The answer to the question, then the check of the step once more: an app can be opened
    /// between the plan and the answer.
    fn go(&self, step: &Step, what: &str) -> bool {
        if !self.agree(step.consent, what) {
            return false;
        }
        if plan::passes_check(step) {
            return true;
        }
        let why = step
            .skipped
            .as_deref()
            .unwrap_or("its check no longer passes");
        self.skipped(step, why);
        false
    }

    /// Lists the targets, asks, and moves them to the Trash.
    fn run_trash(&self, step: &Step, targets: &[Target]) {
        self.describe_targets(targets);
        // Only a forced plan has these, and the user must see what the force takes
        for target in targets.iter().filter(|target| target.secret.is_some()) {
            let place = ui::short(&target.path, self.guard.home());
            let warning = self.paint.red("holds a key or secret");
            ui::say(&format!("      {place} {warning}"));
        }
        let total = targets.iter().map(|target| target.size).sum();
        let place = match targets {
            [only] if only.parts.is_empty() => ui::short(&only.path, self.guard.home()),
            [only] => format!(
                "{} items no recent build used in {}",
                only.parts.len(),
                ui::short(&only.path, self.guard.home())
            ),
            many => format!("{} items", many.len()),
        };
        let what = format!(
            "trash {} {}: {place}",
            self.paint.size(total),
            self.paint.bold(&step.name)
        );
        if self.go(step, &what) {
            let mut paths: Vec<&Path> = Vec::new();
            for target in targets {
                // A build that started after the plan may use what the plan took
                let is_building =
                    cargo::is_target(&target.path) && cargo::is_building(&target.path);
                if is_building {
                    self.kept(&target.path, "a build is running in it");
                } else if target.parts.is_empty() {
                    paths.push(&target.path);
                } else {
                    paths.extend(target.parts.iter().map(|part| &**part));
                }
            }
            self.trash(&step.name, &paths, Kind::Files);
        }
    }

    fn run(&self, plan: &Plan) {
        let step = &plan.step;
        self.describe_kept(step, &plan.kept);
        match &plan.work {
            Work::Nothing => return,
            Work::Skipped(why) => {
                self.skipped(step, why);
                return;
            }
            Work::Command(_) | Work::Trash(_) | Work::Worktrees(_) => {}
        }
        if let Some(note) = &step.note {
            ui::say(&format!("  {}", self.paint.dim(note)));
        }
        match &plan.work {
            Work::Nothing | Work::Skipped(_) => {}
            Work::Command(command) => {
                let what = format!("run {}: {command}", self.paint.bold(&step.name));
                if self.go(step, &what) {
                    run_command(command, self.paint);
                }
            }
            Work::Trash(targets) => self.run_trash(step, targets),
            Work::Worktrees(worktrees) => {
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
                    ui::say(&format!(
                        "      {}  {} {}{caution}",
                        self.paint.size(*size),
                        ui::short(&worktree.path, self.guard.home()),
                        self.paint.dim(&format!("({landed} {})", worktree.branch))
                    ));
                }
                let total = worktrees.iter().map(|(_, size)| *size).sum();
                let count = match worktrees.len() {
                    1 => "1 worktree, the branch stays".to_owned(),
                    many => format!("{many} worktrees, the branches stay"),
                };
                let what = format!(
                    "trash {} {}: {count}",
                    self.paint.size(total),
                    self.paint.bold(&step.name)
                );
                if self.go(step, &what) {
                    // Asked again, the answer can come long after the plan. What the plan showed
                    // may go, anything new to lose keeps the worktree
                    let mut ready: Vec<&Path> = Vec::new();
                    for (worktree, _) in worktrees {
                        let now = worktrees::caution(&worktree.path);
                        if now.is_none() || now == worktree.caution {
                            ready.push(&worktree.path);
                        } else {
                            self.kept(&worktree.path, "it changed since the plan");
                        }
                    }
                    self.trash(&step.name, &ready, Kind::Worktree);
                    let mut repositories: Vec<&Path> = worktrees
                        .iter()
                        .map(|(worktree, _)| &*worktree.repository)
                        .collect();
                    repositories.sort_unstable();
                    repositories.dedup();
                    for repository in repositories {
                        if !worktrees::prune(repository) {
                            let failed = self.paint.red("failed:");
                            let place = ui::short(repository, self.guard.home());
                            ui::say(&format!("  {failed} git worktree prune in {place}"));
                        }
                    }
                }
            }
        }
    }
}

fn run_command(command: &str, paint: Paint) {
    let status = Command::new("sh").args(["-c", command]).status();
    match status {
        Ok(status) if status.success() => {}
        Ok(status) => ui::say(&format!("  {} {command} ({status})", paint.red("failed:"))),
        Err(error) => ui::say(&format!("  {} {command} ({error})", paint.red("failed:"))),
    }
}

fn empty_trash(paint: Paint) {
    let script = r#"tell application "Finder" to empty trash"#;
    let emptied = Command::new("osascript")
        .args(["-e", script])
        .status()
        .is_ok_and(|status| status.success());
    if !emptied {
        ui::say(&format!(
            "  {} could not empty the Trash",
            paint.red("failed:")
        ));
    }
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
    ui::say(&paint.dim("and the home folder, each top-level folder of it, and every git checkout"));
}

/// Lists the paths, or what is in them, largest first by what removing each one frees.
fn du(depth: Depth, shown: Rows, paths: &[PathBuf], home: &Path, paint: Paint) {
    let mut rows: Vec<(String, Size, Option<SystemTime>)> = Vec::new();
    let mut total = Tally::default();
    let mut listed: Vec<PathBuf> = Vec::new();
    for path in paths {
        if fs::symlink_metadata(path).is_err() {
            ui::note(&format!(
                "{} {}: no such file or folder",
                paint.red("skipped"),
                path.display()
            ));
            continue;
        }
        let entries: Vec<PathBuf> = match fs::read_dir(path) {
            Ok(entries) if depth == Depth::Entries => {
                entries.flatten().map(|entry| entry.path()).collect()
            }
            _ => vec![path.clone()],
        };
        listed.extend(entries);
    }

    let label = |entry: &Path| ui::short(entry, home);
    let spinner = Spinner::start(listed.iter().map(|entry| label(entry)).collect(), paint);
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
        total.merge(tally);
    }
    spinner.finish();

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

fn clean(request: &Clean, steps: Vec<Step>, session: &Session) -> Result<()> {
    let mut steps = select(steps, &request.names, request.care == Care::Force)?;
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
    let before = free_text(home);
    let now = SystemTime::now();

    let spinner = Spinner::start(steps.iter().map(|step| step.name.clone()).collect(), paint);
    let mut plans: Vec<Plan> = thread::scope(|scope| {
        let spinner = &spinner;
        let workers: Vec<_> = steps
            .iter()
            .map(|step| {
                scope.spawn(move || {
                    let plan = plan::plan(step, &session.guard, now, request.care);
                    spinner.done(&step.name);
                    plan
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| worker.join().expect("a planning thread panicked"))
            .collect()
    });
    spinner.finish();

    // Largest first, commands last since their effect is not known ahead
    plans.retain(|plan| plan.size().is_none_or(|size| size.allocated >= request.min));
    plans.sort_by_key(|plan| {
        let frees = plan.size().map(|size| size.frees);
        (frees.is_none(), Reverse(frees))
    });

    ui::say(&format!("\n{}", paint.title("Reclaiming")));
    if plans.is_empty() {
        ui::say("  nothing to clean");
    }
    for plan in &plans {
        session.run(plan);
    }

    // Always a question: the Trash also holds what the user put there
    if session.mode != Mode::DryRun && request.trash == Trash::Empty {
        let items = fs::read_dir(home.join(".Trash")).map_or(0, Iterator::count);
        let what = format!("empty the Trash for good, all {items} items in it");
        if session.agree(Consent::AlwaysAsk, &what) {
            empty_trash(paint);
        }
    }

    ui::say("");
    let free = paint.bold("free space:");
    if session.mode == Mode::DryRun {
        let note = paint.dim("Dry run, nothing changed.");
        ui::say(&format!("{free} {}. {note}", paint.green(&before)));
    } else {
        ui::say(&format!(
            "{free} {before} before, {} now",
            paint.green(&free_text(home))
        ));
        if request.trash == Trash::Keep {
            ui::say("Empty the Trash to release what was moved there, or pass --empty-trash.");
        }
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
    let guard = Guard::new(home, here).protecting(&config.protect);

    match request {
        Request::Help | Request::Version => {}
        Request::List => list(&config.steps, &guard, paint),
        Request::Du(depth, rows, paths) => du(depth, rows, &paths, guard.home(), paint),
        Request::Why(path) => why(&path, &config.steps, &guard, paint),
        Request::Clean(request) => {
            let session = Session {
                mode: request.mode,
                tty: env::var_os("RECLAIM_TTY")
                    .map_or_else(|| PathBuf::from("/dev/tty"), PathBuf::from),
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
            names(&select(steps.clone(), &[], false).unwrap()),
            ["uv", "npm"]
        );
        assert_eq!(
            names(&select(steps.clone(), &args("templates"), false).unwrap()),
            ["templates"]
        );
        assert_eq!(
            names(&select(steps.clone(), &args("caches"), false).unwrap()),
            ["uv", "npm"]
        );
        assert!(select(steps, &args("nope"), false).is_err());
    }

    #[test]
    fn a_forced_step_runs_only_when_named_with_force() {
        let steps = vec![
            step("uv", Some("caches"), Consent::Default),
            step("hf-cache", Some("models"), Consent::Forced),
        ];
        assert_eq!(names(&select(steps.clone(), &[], true).unwrap()), ["uv"]);
        assert!(select(steps.clone(), &args("hf-cache"), false).is_err());
        assert_eq!(
            names(&select(steps.clone(), &args("models"), false).unwrap()),
            Vec::<&str>::new()
        );
        assert_eq!(
            names(&select(steps, &args("hf-cache"), true).unwrap()),
            ["hf-cache"]
        );
    }
}
