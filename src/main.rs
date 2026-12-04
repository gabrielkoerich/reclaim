//! Finds and frees disk space on a developer machine.

mod config;
mod plan;
mod size;
mod ui;
mod worktrees;

use std::{
    cmp::Reverse,
    env,
    ffi::CString,
    fs,
    io::{self, IsTerminal},
    mem::MaybeUninit,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    thread,
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
#[cfg(target_os = "macos")]
use trash::macos::{DeleteMethod, TrashContextExtMacos};

use crate::{
    config::{Consent, Step},
    plan::{Plan, Target, Work},
    size::{Human, Size, Tally},
    ui::{Color, Paint},
    worktrees::Landed,
};

const USAGE: &str = "\
usage: reclaim [-n | --yes] [--min SIZE] [--empty-trash] [name ...]
       reclaim du [-s] [path ...]
       reclaim --list

Asks before each step. Files go to the Trash.

  -n, --dry-run   print the plan and change nothing
  -y, --yes       do every step without asking, except the ones marked always-ask
      --min SIZE  skip what frees less, such as 500M or 1G
      --empty-trash  empty the Trash at the end
      --list      list the steps and stop
  name            a step or a group, to run only those

Steps come from the built-in list and from ~/.config/reclaim/steps.toml.
A size such as `18.2G (frees 3.1G)` means copy-on-write clones elsewhere keep the rest.

reclaim du lists what is in a folder, largest first, with three sizes:
  du     blocks allocated, as du counts them, every clone in full
  real   the same with blocks shared inside the entry counted once
  frees  what removing the entry gives back
  -s     one line per path, not one per entry in it";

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

#[derive(Debug)]
enum Request {
    Help,
    List,
    Du(Depth, Vec<PathBuf>),
    Clean(Clean),
}

#[derive(Debug)]
struct Clean {
    mode: Mode,
    trash: Trash,
    min: u64,
    names: Vec<String>,
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Request> {
    let mut clean = Clean {
        mode: Mode::Ask,
        trash: Trash::Keep,
        min: 0,
        names: Vec::new(),
    };
    let mut list = false;
    let mut args = args.into_iter().peekable();
    if args.next_if(|arg| arg == "du").is_some() {
        return parse_du(args);
    }
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Request::Help),
            "-n" | "--dry-run" => clean.mode = Mode::DryRun,
            "-y" | "--yes" => clean.mode = Mode::Yes,
            "--ask" => clean.mode = Mode::Ask,
            "--empty-trash" => clean.trash = Trash::Empty,
            "--list" => list = true,
            "--min" => {
                let value = args.next().context("--min needs a size, such as 500M")?;
                clean.min = size::parse(&value)
                    .with_context(|| format!("--min {value}: not a size, try 500M or 1G"))?;
            }
            option if option.starts_with('-') => bail!("unknown option {option}"),
            _ => clean.names.push(arg),
        }
    }
    Ok(if list {
        Request::List
    } else {
        Request::Clean(clean)
    })
}

fn parse_du(args: impl Iterator<Item = String>) -> Result<Request> {
    let mut depth = Depth::Entries;
    let mut paths: Vec<PathBuf> = Vec::new();
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Request::Help),
            "-s" => depth = Depth::Summary,
            option if option.starts_with('-') => bail!("unknown option {option}"),
            _ => paths.push(PathBuf::from(arg)),
        }
    }
    if paths.is_empty() {
        paths.push(PathBuf::from("."));
    }
    Ok(Request::Du(depth, paths))
}

/// The steps to run: the named ones, or every step that is not opt-in.
fn select(steps: Vec<Step>, names: &[String]) -> Result<Vec<Step>> {
    if names.is_empty() {
        return Ok(steps
            .into_iter()
            .filter(|step| step.consent != Consent::OptIn)
            .collect());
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
        .collect())
}

/// Bytes free for the user on the volume that holds `path`.
#[cfg_attr(
    not(target_os = "macos"),
    expect(
        clippy::useless_conversion,
        reason = "the block count is 32 bits wide on macOS"
    )
)]
fn free_bytes(path: &Path) -> Option<u64> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut volume = MaybeUninit::<libc::statvfs>::zeroed();
    // SAFETY: the path is NUL terminated and `volume` is a live buffer of the right type
    let status = unsafe { libc::statvfs(c_path.as_ptr(), volume.as_mut_ptr()) };
    if status != 0 {
        return None;
    }
    // SAFETY: statvfs returned 0, so it filled the buffer
    let volume = unsafe { volume.assume_init() };
    Some(u64::from(volume.f_bavail).saturating_mul(volume.f_frsize))
}

fn free_text(home: &Path) -> String {
    free_bytes(home).map_or_else(|| "unknown".to_owned(), |bytes| Human(bytes).to_string())
}

struct Session {
    mode: Mode,
    home: PathBuf,
    tty: PathBuf,
    paint: Paint,
}

impl Session {
    /// Says whether to do a step: never on a dry run, on a yes answer when asking.
    fn agree(&self, consent: Consent, what: &str) -> bool {
        match (self.mode, consent) {
            (Mode::DryRun, Consent::AlwaysAsk) => {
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
            (Mode::Ask, _) | (Mode::Yes, Consent::AlwaysAsk) => {
                ui::confirm(what, &self.tty, self.paint)
            }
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
            ui::say(&format!(
                "      {}  {}",
                self.paint.size(target.size),
                ui::short(&target.path, &self.home)
            ));
        }
        let rest = targets.len() - listed.len();
        if rest > 0 && !listed.is_empty() {
            ui::say(&format!("      and {rest} more"));
        }
    }

    fn run(&self, plan: &Plan) {
        let step = &plan.step;
        if let Some(note) = &step.note {
            ui::say(&format!("  {}", self.paint.dim(note)));
        }
        match &plan.work {
            Work::Command(command) => {
                let what = format!("run {}: {command}", self.paint.bold(&step.name));
                if self.agree(step.consent, &what) {
                    run_command(command, self.paint);
                }
            }
            Work::Trash(targets) => {
                self.describe_targets(targets);
                let total = targets.iter().map(|target| target.size).sum();
                let place = match targets.as_slice() {
                    [only] => ui::short(&only.path, &self.home),
                    many => format!("{} items", many.len()),
                };
                let what = format!(
                    "trash {} {}: {place}",
                    self.paint.size(total),
                    self.paint.bold(&step.name)
                );
                if self.agree(step.consent, &what) {
                    let paths: Vec<&Path> = targets.iter().map(|target| &*target.path).collect();
                    trash(&paths, self.paint);
                }
            }
            Work::Worktrees(worktrees) => {
                for (worktree, size) in worktrees {
                    let landed = match worktree.landed {
                        Landed::Merged => "merged",
                        Landed::Squashed => "squashed",
                    };
                    ui::say(&format!(
                        "      {}  {} {}",
                        self.paint.size(*size),
                        ui::short(&worktree.path, &self.home),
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
                if self.agree(step.consent, &what) {
                    let paths: Vec<&Path> = worktrees
                        .iter()
                        .map(|(worktree, _)| &*worktree.path)
                        .collect();
                    trash(&paths, self.paint);
                    let mut repositories: Vec<&Path> = worktrees
                        .iter()
                        .map(|(worktree, _)| &*worktree.repository)
                        .collect();
                    repositories.sort_unstable();
                    repositories.dedup();
                    for repository in repositories {
                        if !worktrees::prune(repository) {
                            let failed = self.paint.red("failed:");
                            let place = ui::short(repository, &self.home);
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

#[cfg(target_os = "macos")]
fn trash(paths: &[&Path], paint: Paint) {
    // Finder is the default and needs automation permission, the file manager does not
    let mut context = trash::TrashContext::default();
    context.set_delete_method(DeleteMethod::NsFileManager);
    if let Err(error) = context.delete_all(paths) {
        ui::say(&format!("  {} {error}", paint.red("failed:")));
    }
}

#[cfg(not(target_os = "macos"))]
fn trash(_paths: &[&Path], paint: Paint) {
    let failed = paint.red("failed:");
    ui::say(&format!(
        "  {failed} the Trash is only supported on macOS for now"
    ));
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

fn list(steps: &[Step], paint: Paint) {
    for step in steps {
        let group = step.group.as_deref().unwrap_or("-");
        let consent = match step.consent {
            Consent::Default => "",
            Consent::AlwaysAsk => "  always asks",
            Consent::OptIn => "  opt-in",
        };
        ui::say(&format!(
            "{:<20} {:<12}{}",
            paint.bold(&step.name),
            group,
            paint.dim(consent)
        ));
    }
}

/// Lists the paths, or what is in them, largest first by what removing each one frees.
fn du(depth: Depth, paths: &[PathBuf], home: &Path, paint: Paint) {
    let mut rows: Vec<(String, Size)> = Vec::new();
    let mut total = Tally::default();
    ui::note(&paint.dim("measuring..."));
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
        for entry in entries {
            let tally = Tally::of(&entry);
            let name = match (depth, entry.file_name()) {
                (Depth::Entries, Some(name)) if paths.len() == 1 => {
                    name.to_string_lossy().into_owned()
                }
                _ => ui::short(&entry, home),
            };
            let name = if entry.is_dir() && !entry.is_symlink() {
                format!("{name}/")
            } else {
                name
            };
            rows.push((name, tally.size()));
            total.merge(tally);
        }
    }
    rows.sort_by(|(a_name, a), (b_name, b)| {
        let key = |size: &Size| (size.frees, size.unique, size.allocated);
        key(b).cmp(&key(a)).then_with(|| a_name.cmp(b_name))
    });

    let header = format!("{:>7} {:>7} {:>7}", "du", "real", "frees");
    ui::say(&paint.dim(&header));
    let line = |name: &str, size: Size| {
        let allocated = paint.dim(&format!("{:>7}", Human(size.allocated)));
        let unique = format!("{:>7}", Human(size.unique));
        let frees = paint.yellow(&format!("{:>7}", Human(size.frees)));
        ui::say(&format!("{allocated} {unique} {frees}  {name}"));
    };
    for (name, size) in &rows {
        line(name, *size);
    }
    if rows.len() > 1 {
        line(&paint.bold("total"), total.size());
    }
}

fn clean(request: &Clean, steps: Vec<Step>, session: &Session) -> Result<()> {
    let steps = select(steps, &request.names)?;
    let paint = session.paint;
    let home = session.home.as_path();
    let before = free_text(home);
    let now = SystemTime::now();

    ui::note(&paint.dim("measuring..."));
    let mut plans: Vec<Plan> = thread::scope(|scope| {
        let workers: Vec<_> = steps
            .iter()
            .map(|step| scope.spawn(move || plan::plan(step, home, now)))
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| worker.join().expect("a planning thread panicked"))
            .collect()
    });

    // Largest first, commands last since their effect is not known ahead
    plans.retain(|plan| plan.size().is_none_or(|size| size.allocated >= request.min));
    plans.sort_by_key(|plan| {
        let frees = plan.size().map(|size| size.frees);
        (frees.is_none(), Reverse(frees))
    });

    ui::say(&format!("\n{}", paint.rainbow("== reclaim ==")));
    if plans.is_empty() {
        ui::say("  nothing to clean");
    }
    for plan in &plans {
        session.run(plan);
    }

    if session.mode != Mode::DryRun
        && request.trash == Trash::Empty
        && session.agree(Consent::Default, "empty the Trash")
    {
        empty_trash(paint);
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
    if matches!(request, Request::Help) {
        ui::say(USAGE);
        return Ok(());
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
    let xdg = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let steps = config::load(&config::user_file(&home, xdg.as_deref()))?;

    match request {
        Request::Help => {}
        Request::List => list(&steps, paint),
        Request::Du(depth, paths) => du(depth, &paths, &home, paint),
        Request::Clean(request) => {
            let session = Session {
                mode: request.mode,
                tty: env::var_os("RECLAIM_TTY")
                    .map_or_else(|| PathBuf::from("/dev/tty"), PathBuf::from),
                home,
                paint,
            };
            clean(&request, steps, &session)?;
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
    use crate::config::Action;

    fn step(name: &str, group: Option<&str>, consent: Consent) -> Step {
        Step {
            name: name.to_owned(),
            group: group.map(str::to_owned),
            needs: None,
            check: None,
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
    fn opt_in_steps_run_only_when_named() {
        let steps = vec![
            step("uv", Some("caches"), Consent::Default),
            step("templates", None, Consent::OptIn),
            step("npm", Some("caches"), Consent::AlwaysAsk),
        ];
        assert_eq!(names(&select(steps.clone(), &[]).unwrap()), ["uv", "npm"]);
        assert_eq!(
            names(&select(steps.clone(), &args("templates")).unwrap()),
            ["templates"]
        );
        assert_eq!(
            names(&select(steps.clone(), &args("caches")).unwrap()),
            ["uv", "npm"]
        );
        assert!(select(steps, &args("nope")).is_err());
    }
}
