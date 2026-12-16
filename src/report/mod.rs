//! The report printed at the end of a run: what was cleaned, what is in the Trash, and what
//! was not cleaned.

pub(crate) mod outcome;

use std::path::Path;

use self::outcome::{Outcome, Status};
use crate::{
    bin::Unknown,
    plan::{self, Going, Kept, Plan, Work},
    size::{Human, Size},
    ui::{self, Paint},
};

/// How many kept items of one step are listed before the rest share a line.
const LISTED_KEPT: usize = 8;

/// What a run did, gathered for the report.
#[derive(Debug)]
pub(crate) struct Report<'a> {
    /// The plans that ran, for what they kept when they were made.
    pub(crate) taken: &'a [Plan],
    /// What each plan that ran did, in the order of `taken`.
    pub(crate) outcomes: &'a [Outcome],
    /// The plans with work that the user did not tick, less what a ticked plan moved.
    pub(crate) unticked: &'a [Plan],
    /// The plans with nothing to do or skipped.
    pub(crate) idle: &'a [&'a Plan],
    /// The steps that did not apply at all.
    pub(crate) quiet: &'a [String],
    /// What the Trash holds, or why that is unknown.
    pub(crate) trash: Result<u64, Unknown>,
    pub(crate) trash_folder: &'a Path,
    /// No desktop runs, so nothing empties the Trash unless reclaim does.
    pub(crate) headless: bool,
    pub(crate) emptying: Emptying,
    /// The free space before and after the run.
    pub(crate) free: (Option<u64>, Option<u64>),
}

/// What became of the Trash at the end of the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Emptying {
    /// No `--empty-trash`.
    NotAsked,
    /// `--empty-trash` was given, and the user said no or emptying failed.
    NotDone,
    Done,
}

/// One line of a section: a name, a figure, and what follows them.
struct Line {
    name: String,
    figure: String,
    detail: String,
}

/// The moves of each outcome as [`plan::taken_out`] reads them. A target that went in part
/// adds no size, as [`Outcome::moved_size`] does not count it, so in a chain of three the
/// outer one takes what it held
fn moves<'a>(outcomes: &'a [Outcome], taken: &'a [Plan]) -> Vec<Going<'a>> {
    let mut found: Vec<Going<'a>> = Vec::new();
    for (index, outcome) in outcomes.iter().enumerate() {
        let targets = taken
            .iter()
            .find(|plan| plan.step.name == outcome.name())
            .and_then(|plan| match &plan.work {
                Work::Trash(targets) => Some(targets.as_slice()),
                Work::Command(_) | Work::Worktrees(_) | Work::Nothing | Work::Skipped(_) => None,
            })
            .unwrap_or_default();
        for moved in outcome.moves() {
            // Which parts went is not recorded, so a part move holds nothing
            if moved.items < moved.total {
                found.push((index, &*moved.path, Vec::new(), Size::default()));
                continue;
            }

            let going = targets
                .iter()
                .find(|target| target.path == moved.path)
                .map_or_else(|| vec![&*moved.path], plan::going);
            found.push((index, &*moved.path, going, moved.size));
        }
    }
    found
}

/// Takes out of each move what another step moved inside it before, so nested steps count
/// once. A held path that stayed, as a build started in it, counts under the step that took it
pub(crate) fn count_once(outcomes: &mut [Outcome], taken: &[Plan]) {
    let entries = moves(outcomes, taken);
    let owners: Vec<usize> = entries.iter().map(|(owner, ..)| *owner).collect();
    let taken_out = plan::taken_out(&entries);
    let mut index = 0;
    let mut last = None;
    for (owner, by) in owners.into_iter().zip(taken_out) {
        if last != Some(owner) {
            index = 0;
            last = Some(owner);
        }
        if let Some(outcome) = outcomes.get_mut(owner) {
            outcome.shrink(index, by);
        }
        index += 1;
    }
}

/// The paths that went to the Trash in this run.
struct Gone<'a>(Vec<&'a Path>);

impl<'a> Gone<'a> {
    fn new(outcomes: &'a [Outcome], taken: &'a [Plan]) -> Self {
        let paths = moves(outcomes, taken)
            .into_iter()
            .flat_map(|(_, _, going, _)| going)
            .collect();
        Self(paths)
    }

    /// Whether `path` is or is under a path that went.
    fn holds(&self, path: &Path) -> bool {
        self.0.iter().any(|moved| path.starts_with(moved))
    }

    /// The kept items that are still there.
    fn stayed<'k>(&self, kept: impl IntoIterator<Item = &'k Kept>) -> Vec<Kept> {
        kept.into_iter()
            .filter(|kept| !self.holds(&kept.path))
            .cloned()
            .collect()
    }
}

/// The unticked plans less every target and kept item under a path that a ticked plan moved.
/// A plan with nothing left to move is dropped
pub(crate) fn still_unticked(
    unticked: &[&Plan],
    outcomes: &[Outcome],
    taken: &[Plan],
) -> Vec<Plan> {
    let gone = Gone::new(outcomes, taken);
    let is_gone = |path: &Path| gone.holds(path);
    let mut left: Vec<Plan> = Vec::new();
    for plan in unticked {
        let mut plan = (*plan).clone();
        match &mut plan.work {
            Work::Trash(targets) => targets.retain(|target| !is_gone(&target.path)),
            Work::Worktrees(worktrees) => {
                worktrees.retain(|(worktree, _)| !is_gone(&worktree.path));
            }
            Work::Command(_) | Work::Nothing | Work::Skipped(_) => {}
        }
        plan.kept.retain(|kept| !is_gone(&kept.path));
        let empty = match &plan.work {
            Work::Trash(targets) => targets.is_empty(),
            Work::Worktrees(worktrees) => worktrees.is_empty(),
            Work::Command(_) | Work::Nothing | Work::Skipped(_) => false,
        };
        if !empty {
            left.push(plan);
        }
    }
    left
}

/// The lines of the report.
pub(crate) fn render(report: &Report<'_>, home: &Path, paint: Paint) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(paint.title("Cleaned"));
    lines.extend(cleaned(report.outcomes, paint));
    lines.push(paint.title(if report.emptying == Emptying::Done {
        "Emptied from the Trash"
    } else {
        "In the Trash"
    }));
    lines.extend(in_the_trash(report, home, paint));
    lines.push(paint.title("Not cleaned"));
    lines.extend(not_cleaned(report, home, paint));
    let (before, after) = report.free;
    let known =
        |bytes: Option<u64>| bytes.map_or_else(|| "unknown".to_owned(), |b| Human(b).to_string());
    lines.push(format!(
        "{} {} before, {} now",
        paint.bold("free space:"),
        known(before),
        paint.green(&known(after))
    ));
    lines
}

/// Each step that ran with what it freed, then the total.
fn cleaned(outcomes: &[Outcome], paint: Paint) -> Vec<String> {
    let mut rows: Vec<Line> = Vec::new();
    let mut freed: u64 = 0;
    let mut commands: Vec<i128> = Vec::new();
    for outcome in outcomes {
        if !outcome.moves().is_empty() {
            let size = outcome.moved_size();
            freed += size.frees;
            let detail = if outcome.is_partial() {
                "partly, see Not cleaned".to_owned()
            } else if size.is_mostly_shared() {
                format!(
                    "of {}, clones elsewhere keep the rest",
                    Human(size.allocated)
                )
            } else {
                String::new()
            };
            rows.push(Line {
                name: outcome.name().to_owned(),
                figure: Human(size.frees).to_string(),
                detail,
            });
        }
        let Some(ran) = outcome.command() else {
            continue;
        };
        let change = ran
            .free
            .map(|(before, after)| i128::from(after) - i128::from(before));
        commands.extend(change);
        let detail = match &ran.status {
            Status::Succeeded => format!("ran {}, exit status: 0", ran.command),
            Status::Failed(status) => format!("ran {}, {status}", ran.command),
            Status::NotStarted(why) => format!("{} did not start: {why}", ran.command),
        };
        rows.push(Line {
            name: outcome.name().to_owned(),
            figure: change.map_or_else(|| "unknown".to_owned(), about),
            detail,
        });
    }
    if rows.is_empty() {
        return vec![format!("  {}", paint.dim("nothing"))];
    }
    let detail = match commands.len() {
        0 => String::new(),
        count => format!(
            "and {} from {}",
            about(commands.iter().sum()),
            plural(count, "command", "commands")
        ),
    };
    rows.push(Line {
        name: "total".to_owned(),
        figure: Human(freed).to_string(),
        detail,
    });
    table(&rows, paint)
}

/// What this run moved to the Trash, per step, then what the Trash holds now.
/// What the Trash holds and how the space comes back. A refused Trash only says why, as
/// `--empty-trash` would refuse it too.
fn trash_lines(report: &Report<'_>, home: &Path, paint: Paint) -> Vec<String> {
    let folder = ui::short(report.trash_folder, home);
    let holds = match &report.trash {
        Ok(bytes) => format!(
            "The Trash in {folder} holds {} now.",
            paint.yellow(&Human(*bytes).to_string())
        ),
        Err(Unknown::Unread(what)) => format!("{what}."),
        Err(Unknown::Refused(why)) => {
            return vec![format!("  reclaim refuses the Trash: {why}.")];
        }
    };
    let comes_back = match report.emptying {
        Emptying::Done => "It was emptied, so the space is back.",
        Emptying::NotDone => "The space comes back only when it is emptied.",
        Emptying::NotAsked => {
            "The space comes back only when it is emptied, or pass --empty-trash."
        }
    };
    let mut lines = vec![format!("  {holds} {comes_back}")];
    if report.headless && report.emptying != Emptying::Done {
        lines.push(format!(
            "  {}",
            paint.dim(
                "No desktop runs here, so nothing empties the Trash on its own. Pass \
                 --empty-trash to free the space."
            )
        ));
    }
    lines
}

fn in_the_trash(report: &Report<'_>, home: &Path, paint: Paint) -> Vec<String> {
    let rows: Vec<Line> = report
        .outcomes
        .iter()
        .filter(|outcome| !outcome.moves().is_empty())
        .map(|outcome| Line {
            name: outcome.name().to_owned(),
            figure: plural(outcome.moved_items(), "item", "items"),
            detail: paint.size(outcome.moved_size()),
        })
        .collect();
    let mut lines = if rows.is_empty() {
        vec![format!("  {}", paint.dim("nothing from this run"))]
    } else {
        table(&rows, paint)
    };
    lines.extend(trash_lines(report, home, paint));
    for outcome in report.outcomes {
        if let Some(left) = outcome.left_behind() {
            lines.push(format!(
                "  {} {} of {} are still in {}",
                paint.red("left:"),
                plural(left.files, "file", "files"),
                paint.bold(outcome.name()),
                ui::short(&left.bundle, home)
            ));
        }
    }
    lines
}

/// The steps not ticked, every kept item and failure, then the steps with nothing to do.
fn not_cleaned(report: &Report<'_>, home: &Path, paint: Paint) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let rows: Vec<Line> = report
        .unticked
        .iter()
        .map(|plan| Line {
            name: plan.step.name.clone(),
            figure: "not ticked".to_owned(),
            detail: plan
                .size()
                .map_or_else(|| "run".to_owned(), |size| paint.size(size)),
        })
        .collect();
    lines.extend(table(&rows, paint));
    // A kept path can still go with a step that holds it, as the worktrees step takes a target
    let gone = Gone::new(report.outcomes, report.taken);
    for plan in report.unticked.iter().chain(report.idle.iter().copied()) {
        lines.extend(kept(&plan.step.name, &gone.stayed(&plan.kept), home, paint));
    }
    for outcome in report.outcomes {
        let name = outcome.name();
        let planned = report
            .taken
            .iter()
            .find(|plan| plan.step.name == name)
            .map(|plan| plan.kept.as_slice())
            .unwrap_or_default();
        let every = gone.stayed(planned.iter().chain(outcome.keeps()));
        lines.extend(kept(name, &every, home, paint));
        for error in outcome.errors() {
            lines.push(format!(
                "  {} {}: {error}",
                paint.red("failed"),
                paint.bold(name)
            ));
        }
        if let Some(ran) = outcome.command() {
            match &ran.status {
                Status::Succeeded => {}
                Status::Failed(why) | Status::NotStarted(why) => lines.push(format!(
                    "  {} {}: {} ({why})",
                    paint.red("failed"),
                    paint.bold(name),
                    ran.command
                )),
            }
        }
    }
    let mut parts: Vec<String> = Vec::new();
    let nothing: Vec<&str> = report
        .idle
        .iter()
        .filter(|plan| plan.work == Work::Nothing)
        .map(|plan| plan.step.name.as_str())
        .chain(report.quiet.iter().map(String::as_str))
        .collect();
    if !nothing.is_empty() {
        parts.push(format!("nothing to do: {}", nothing.join(", ")));
    }
    let skipped: Vec<String> = report
        .idle
        .iter()
        .filter_map(|plan| match &plan.work {
            Work::Skipped(why) => Some(format!("{} ({why})", plan.step.name)),
            Work::Nothing | Work::Command(_) | Work::Trash(_) | Work::Worktrees(_) => None,
        })
        .chain(report.outcomes.iter().filter_map(|outcome| {
            outcome
                .why_skipped()
                .map(|why| format!("{} ({why})", outcome.name()))
        }))
        .collect();
    if !skipped.is_empty() {
        parts.push(format!("skipped: {}", skipped.join(", ")));
    }
    if !parts.is_empty() {
        lines.push(format!("  {}", paint.dim(&parts.join("  "))));
    }
    if lines.is_empty() {
        lines.push(format!("  {}", paint.dim("nothing")));
    }
    lines
}

/// The kept items of one step with their reasons, the first few of them.
fn kept(name: &str, kept: &[Kept], home: &Path, paint: Paint) -> Vec<String> {
    let mut lines: Vec<String> = kept
        .iter()
        .take(LISTED_KEPT)
        .map(|kept| {
            format!(
                "  {} {} {}: {}",
                paint.red("kept"),
                paint.bold(name),
                ui::short(&kept.path, home),
                paint.dim(&kept.why)
            )
        })
        .collect();
    if kept.len() > LISTED_KEPT {
        let rest = kept.len() - LISTED_KEPT;
        lines.push(format!(
            "  {} {} and {rest} more",
            paint.red("kept"),
            paint.bold(name)
        ));
    }
    lines
}

/// The rows with their names and figures padded to line up.
fn table(rows: &[Line], paint: Paint) -> Vec<String> {
    let name_width = rows.iter().map(|row| row.name.len()).max().unwrap_or(0);
    let figure_width = rows
        .iter()
        .map(|row| row.figure.chars().count())
        .max()
        .unwrap_or(0);
    rows.iter()
        .map(|row| {
            let name = paint.bold(&format!("{:<name_width$}", row.name));
            let figure = paint.yellow(&format!("{:>figure_width$}", row.figure));
            let line = format!("  {name}  {figure}  {}", row.detail);
            line.trim_end().to_owned()
        })
        .collect()
}

/// A change of the free space that other processes may also have made, such as `about 1.2G`.
fn about(change: i128) -> String {
    let bytes = u64::try_from(change.unsigned_abs()).unwrap_or(u64::MAX);
    if change < 0 {
        format!("about -{}", Human(bytes))
    } else {
        format!("about {}", Human(bytes))
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        outcome::{Moved, Ran},
        *,
    };
    use crate::{
        bin::Left,
        config::{Action, Consent, Step},
        plan::Target,
        size::Size,
        ui::Color,
    };

    const MEGABYTE: u64 = 1024 * 1024;
    const GIGABYTE: u64 = 1024 * MEGABYTE;

    /// A size with every figure the same, for a tree that shares no blocks.
    fn flat(bytes: u64) -> Size {
        Size {
            allocated: bytes,
            unique: bytes,
            frees: bytes,
        }
    }

    fn home() -> &'static Path {
        Path::new("/Users/someone")
    }

    fn plan(name: &str, work: Work, kept: Vec<Kept>) -> Plan {
        Plan {
            step: Step {
                name: name.to_owned(),
                group: None,
                needs: None,
                check: None,
                skipped: None,
                action: Action::Run("true".to_owned()),
                consent: Consent::Default,
                note: None,
                os: None,
            },
            work,
            kept,
        }
    }

    fn moved(path: &str, size: Size, items: usize) -> Moved {
        Moved {
            path: PathBuf::from(path),
            size,
            items,
            total: items,
        }
    }

    fn kept_item(path: &str, why: &str) -> Kept {
        Kept {
            path: PathBuf::from(path),
            why: why.to_owned(),
        }
    }

    fn render_plain(report: &Report<'_>) -> Vec<String> {
        render(report, home(), Paint(Color::Off))
    }

    fn report<'a>(taken: &'a [Plan], outcomes: &'a [Outcome]) -> Report<'a> {
        Report {
            taken,
            outcomes,
            unticked: &[],
            idle: &[],
            quiet: &[],
            trash: Ok(5 * GIGABYTE),
            trash_folder: Path::new("/Users/someone/.Trash"),
            headless: false,
            emptying: Emptying::NotAsked,
            free: (Some(100 * GIGABYTE), Some(103 * GIGABYTE)),
        }
    }

    #[test]
    fn a_run_reports_all_three_sections() {
        let mut target = Outcome::new("rust-target");
        target.moved(moved(
            "/Users/someone/.worktrees/x/target",
            Size {
                allocated: 18 * GIGABYTE,
                unique: 18 * GIGABYTE,
                frees: 3 * GIGABYTE,
            },
            27,
        ));
        target.kept(kept_item(
            "/Users/someone/code/y/target",
            "a build is running in it",
        ));
        let mut npm = Outcome::new("npm");
        npm.moved(moved("/Users/someone/.npm/_cacache", flat(GIGABYTE), 1));
        let mut brew = Outcome::new("brew");
        brew.ran(Ran {
            command: "brew cleanup".to_owned(),
            status: Status::Succeeded,
            free: Some((100 * GIGABYTE, 100 * GIGABYTE + 200 * MEGABYTE)),
        });
        let mut uv = Outcome::new("uv");
        uv.ran(Ran {
            command: "uv cache prune".to_owned(),
            status: Status::Failed("exit status: 2".to_owned()),
            free: Some((GIGABYTE, GIGABYTE)),
        });
        let taken = [
            plan("rust-target", Work::Trash(Vec::new()), Vec::new()),
            plan(
                "npm",
                Work::Trash(Vec::new()),
                vec![kept_item(
                    "/Users/someone/.npm/.env",
                    "holds a key or secret",
                )],
            ),
            plan("brew", Work::Command("brew cleanup".to_owned()), Vec::new()),
            plan("uv", Work::Command("uv cache prune".to_owned()), Vec::new()),
        ];
        let outcomes = [target, npm, brew, uv];
        let sessions = plan(
            "claude-sessions",
            Work::Trash(vec![Target {
                path: PathBuf::from("/Users/someone/.claude/projects/a"),
                size: flat(2 * GIGABYTE),
                secret: None,
                parts: Vec::new(),
            }]),
            vec![kept_item(
                "/Users/someone/.claude/projects/b",
                "an app has it open",
            )],
        );
        let nothing = plan("bun", Work::Nothing, Vec::new());
        let brave = plan(
            "brave",
            Work::Skipped("Brave is open".to_owned()),
            Vec::new(),
        );
        let unticked = [sessions];
        let idle = [&nothing, &brave];
        let quiet = ["pnpm".to_owned()];
        let report = Report {
            unticked: &unticked,
            idle: &idle,
            quiet: &quiet,
            ..report(&taken, &outcomes)
        };
        assert_eq!(
            render_plain(&report),
            [
                "Cleaned",
                "  rust-target          3.0G  of 18.0G, clones elsewhere keep the rest",
                "  npm                  1.0G",
                "  brew         about 200.0M  ran brew cleanup, exit status: 0",
                "  uv               about 0B  ran uv cache prune, exit status: 2",
                "  total                4.0G  and about 200.0M from 2 commands",
                "In the Trash",
                "  rust-target  27 items  18.0G (frees 3.0G)",
                "  npm            1 item  1.0G",
                "  The Trash in ~/.Trash holds 5.0G now. The space comes back only when it is emptied, \
                 or pass --empty-trash.",
                "Not cleaned",
                "  claude-sessions  not ticked  2.0G",
                "  kept claude-sessions ~/.claude/projects/b: an app has it open",
                "  kept rust-target ~/code/y/target: a build is running in it",
                "  kept npm ~/.npm/.env: holds a key or secret",
                "  failed uv: uv cache prune (exit status: 2)",
                "  nothing to do: bun, pnpm  skipped: brave (Brave is open)",
                "free space: 100.0G before, 103.0G now",
            ]
        );
    }

    #[test]
    fn a_run_that_did_nothing_says_so_in_each_section() {
        let report = Report {
            trash: Err(Unknown::Unread("~/.Trash could not be read".to_owned())),
            free: (None, None),
            ..report(&[], &[])
        };
        assert_eq!(
            render_plain(&report),
            [
                "Cleaned",
                "  nothing",
                "In the Trash",
                "  nothing from this run",
                "  ~/.Trash could not be read. The space comes back only when it is emptied, \
                 or pass --empty-trash.",
                "Not cleaned",
                "  nothing",
                "free space: unknown before, unknown now",
            ]
        );
    }

    #[test]
    fn a_move_that_failed_part_way_reports_what_went_and_what_stayed() {
        let mut sessions = Outcome::new("claude-sessions");
        sessions.moved(moved("/Users/someone/.claude/a", flat(GIGABYTE), 1));
        sessions.moved(Moved {
            total: 300,
            ..moved("/Users/someone/.claude/b", flat(GIGABYTE), 120)
        });
        sessions.failed("the volume has no Trash".to_owned());
        sessions.left(Left {
            bundle: PathBuf::from("/Users/someone/.local/state/reclaim/reclaim claude-sessions"),
            files: 180,
        });
        let taken = [plan("claude-sessions", Work::Trash(Vec::new()), Vec::new())];
        let outcomes = [sessions];
        let report = Report {
            emptying: Emptying::Done,
            trash: Ok(0),
            ..report(&taken, &outcomes)
        };
        let lines = render_plain(&report);
        for expected in [
            "Emptied from the Trash",
            "  claude-sessions  1.0G  partly, see Not cleaned",
            "  claude-sessions  121 items  1.0G",
            "  The Trash in ~/.Trash holds 0B now. It was emptied, so the space is back.",
            "  left: 180 files of claude-sessions are still in \
             ~/.local/state/reclaim/reclaim claude-sessions",
            "  failed claude-sessions: the volume has no Trash",
        ] {
            assert!(
                lines.iter().any(|line| line == expected),
                "{expected}\n{lines:#?}"
            );
        }
    }

    #[test]
    fn a_headless_linux_trash_is_named_and_says_nothing_empties_it() {
        let taken: [Plan; 0] = [];
        let outcomes: [Outcome; 0] = [];
        let headless = "  No desktop runs here, so nothing empties the Trash on its own. \
                        Pass --empty-trash to free the space.";
        let report = Report {
            trash_folder: Path::new("/Users/someone/.local/share/Trash"),
            headless: true,
            trash: Ok(0),
            ..report(&taken, &outcomes)
        };
        let lines = render_plain(&report);
        for expected in [
            "  The Trash in ~/.local/share/Trash holds 0B now. The space comes back only when it \
             is emptied, or pass --empty-trash.",
            headless,
        ] {
            assert!(
                lines.iter().any(|line| line == expected),
                "{expected}\n{lines:#?}"
            );
        }

        let emptied = Report {
            emptying: Emptying::Done,
            ..report
        };
        assert!(
            !render_plain(&emptied).iter().any(|line| line == headless),
            "an emptied Trash needs no hint"
        );
    }

    #[test]
    fn a_refused_trash_says_why() {
        let report = Report {
            trash: Err(Unknown::Refused(
                "the Trash /Trash is not in the home folder".to_owned(),
            )),
            ..report(&[], &[])
        };
        let expected = "  reclaim refuses the Trash: the Trash /Trash is not in the home folder.";
        let lines = render_plain(&Report {
            headless: true,
            ..report
        });
        assert!(
            lines.iter().any(|line| line == expected),
            "{expected}\n{lines:#?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("--empty-trash")),
            "{lines:#?}"
        );
    }

    #[test]
    fn a_command_that_did_not_start_and_a_step_skipped_at_run_time() {
        let mut docker = Outcome::new("docker");
        docker.ran(Ran {
            command: "docker builder prune -f".to_owned(),
            status: Status::NotStarted("no such file".to_owned()),
            free: None,
        });
        let mut brave = Outcome::new("brave");
        brave.skipped("Brave is open".to_owned());
        let taken = [
            plan("docker", Work::Command("docker".to_owned()), Vec::new()),
            plan("brave", Work::Trash(Vec::new()), Vec::new()),
        ];
        let outcomes = [docker, brave];
        let lines = render_plain(&report(&taken, &outcomes));
        for expected in [
            "  docker  unknown  docker builder prune -f did not start: no such file",
            "  total        0B",
            "  failed docker: docker builder prune -f (no such file)",
            "  skipped: brave (Brave is open)",
        ] {
            assert!(
                lines.iter().any(|line| line == expected),
                "{expected}\n{lines:#?}"
            );
        }
        assert!(
            !lines.iter().any(|line| line.starts_with("  brave")),
            "a skipped step cleaned nothing: {lines:#?}"
        );
    }

    #[test]
    fn many_kept_items_share_a_line() {
        let items: Vec<Kept> = (0..10)
            .map(|index| kept_item(&format!("/Users/someone/s/{index}"), "an app has it open"))
            .collect();
        let lines = kept("sessions", &items, home(), Paint(Color::Off));
        assert_eq!(lines.len(), LISTED_KEPT + 1, "{lines:#?}");
        assert_eq!(lines[LISTED_KEPT], "  kept sessions and 2 more");
    }

    #[test]
    fn a_change_of_free_space_can_be_negative() {
        assert_eq!(about(i128::from(MEGABYTE)), "about 1.0M");
        assert_eq!(about(-i128::from(MEGABYTE)), "about -1.0M");
    }

    #[test]
    fn a_declined_empty_trash_does_not_suggest_the_flag() {
        let report = Report {
            emptying: Emptying::NotDone,
            ..report(&[], &[])
        };
        let lines = render_plain(&report);
        assert!(lines.contains(&"In the Trash".to_owned()), "{lines:#?}");
        assert!(
            lines.contains(
                &"  The Trash in ~/.Trash holds 5.0G now. The space comes back only when it is emptied."
                    .to_owned()
            ),
            "{lines:#?}"
        );
    }

    fn target(path: &str, bytes: u64) -> Target {
        Target {
            path: PathBuf::from(path),
            size: flat(bytes),
            secret: None,
            parts: Vec::new(),
        }
    }

    #[test]
    fn a_step_whose_files_a_ticked_step_moved_is_not_listed_as_not_ticked() {
        let jobs = plan(
            "claude-jobs",
            Work::Trash(vec![target("/Users/someone/.claude/jobs/a", 3 * GIGABYTE)]),
            Vec::new(),
        );
        let tmp = plan(
            "claude-job-tmp",
            Work::Trash(vec![
                target("/Users/someone/.claude/jobs/a/tmp", GIGABYTE),
                target("/Users/someone/.claude/jobs/c/tmp", GIGABYTE),
            ]),
            vec![kept_item(
                "/Users/someone/.claude/jobs/a/tmp/.env",
                "holds a key",
            )],
        );
        let target_plan = plan(
            "rust-target",
            Work::Trash(vec![target(
                "/Users/someone/.claude/jobs/a/target",
                GIGABYTE,
            )]),
            Vec::new(),
        );
        let mut outcome = Outcome::new("claude-jobs");
        outcome.moved(moved(
            "/Users/someone/.claude/jobs/a",
            flat(3 * GIGABYTE),
            1,
        ));
        let taken = [jobs];
        let outcomes = [outcome];

        let left = still_unticked(&[&tmp, &target_plan], &outcomes, &taken);
        assert_eq!(
            left.len(),
            1,
            "rust-target went with claude-jobs: {left:#?}"
        );
        assert_eq!(left[0].step.name, "claude-job-tmp");
        assert_eq!(left[0].size().map(|size| size.allocated), Some(GIGABYTE));
        assert!(left[0].kept.is_empty(), "the kept key went with the job");

        let report = Report {
            unticked: &left,
            ..report(&taken, &outcomes)
        };
        let lines = render_plain(&report);
        assert!(
            lines.contains(&"  claude-job-tmp  not ticked  1.0G".to_owned()),
            "{lines:#?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("rust-target")),
            "{lines:#?}"
        );
    }

    #[test]
    fn an_inner_step_that_moved_first_is_taken_out_of_the_outer_one() {
        let taken = [
            plan(
                "claude-job-tmp",
                Work::Trash(vec![target("/h/.claude/jobs/a/tmp", GIGABYTE)]),
                Vec::new(),
            ),
            plan(
                "claude-jobs",
                Work::Trash(vec![
                    target("/h/.claude/jobs/a", 3 * GIGABYTE),
                    target("/h/.claude/jobs/b", 2 * GIGABYTE),
                ]),
                Vec::new(),
            ),
        ];
        let mut tmp = Outcome::new("claude-job-tmp");
        tmp.moved(moved("/h/.claude/jobs/a/tmp", flat(GIGABYTE), 1));
        let mut jobs = Outcome::new("claude-jobs");
        jobs.moved(moved("/h/.claude/jobs/a", flat(3 * GIGABYTE), 1));
        jobs.moved(moved("/h/.claude/jobs/b", flat(2 * GIGABYTE), 1));
        let mut outcomes = [tmp, jobs];
        count_once(&mut outcomes, &taken);
        let sizes: Vec<u64> = outcomes
            .iter()
            .map(|outcome| outcome.moved_size().allocated)
            .collect();
        assert_eq!(sizes, [GIGABYTE, 4 * GIGABYTE], "5.0G in all, not 6.0G");
    }

    #[test]
    fn an_inner_path_kept_at_run_time_counts_under_the_outer_step() {
        let taken = [
            plan(
                "rust-target",
                Work::Trash(vec![target("/h/w/b/target", GIGABYTE)]),
                Vec::new(),
            ),
            plan(
                "old-code",
                Work::Trash(vec![target("/h/w/b", 3 * GIGABYTE)]),
                Vec::new(),
            ),
        ];
        let mut cargo = Outcome::new("rust-target");
        cargo.kept(kept_item("/h/w/b/target", "a build is running in it"));
        let mut code = Outcome::new("old-code");
        code.moved(moved("/h/w/b", flat(3 * GIGABYTE), 1));
        let mut outcomes = [cargo, code];
        count_once(&mut outcomes, &taken);
        assert_eq!(outcomes[1].moved_size().allocated, 3 * GIGABYTE);
    }

    #[test]
    fn of_two_steps_with_the_same_path_the_one_that_runs_first_records_it() {
        let path = "/h/.cache/x";
        let taken = [
            plan(
                "cache",
                Work::Trash(vec![target(path, GIGABYTE)]),
                Vec::new(),
            ),
            plan(
                "same",
                Work::Trash(vec![target(path, GIGABYTE)]),
                Vec::new(),
            ),
        ];
        let paths: Vec<Vec<&Path>> = taken.iter().map(Plan::paths).collect();
        assert_eq!(plan::nested(&paths), [vec![0, 1]], "cache runs first");

        let mut counted = taken.to_vec();
        plan::without_nested(&mut counted);
        let before: Vec<Option<u64>> = counted
            .iter()
            .map(|plan| plan.size().map(|size| size.allocated))
            .collect();
        assert_eq!(before, [Some(GIGABYTE), Some(0)], "the taking line agrees");

        // What the run gives: the first moves the path, the second finds it gone
        let mut cache = Outcome::new("cache");
        cache.moved(moved(path, flat(GIGABYTE), 1));
        let mut same = Outcome::new("same");
        same.kept(kept_item(path, "it is gone"));
        let mut outcomes = [cache, same];
        count_once(&mut outcomes, &taken);
        let lines = render_plain(&report(&taken, &outcomes));
        assert!(lines.contains(&"  cache  1.0G".to_owned()), "{lines:#?}");
        assert!(lines.contains(&"  total  1.0G".to_owned()), "{lines:#?}");
    }

    #[test]
    fn a_kept_item_under_a_path_another_step_moved_is_not_listed() {
        let worktree = "/Users/someone/.worktrees/x";
        let taken = [
            plan(
                "rust-target",
                Work::Trash(vec![target("/Users/someone/code/y/target", GIGABYTE)]),
                vec![kept_item(
                    "/Users/someone/.worktrees/x/target",
                    "a build is running in it",
                )],
            ),
            plan("worktrees", Work::Trash(Vec::new()), Vec::new()),
        ];
        let mut cargo = Outcome::new("rust-target");
        cargo.moved(moved("/Users/someone/code/y/target", flat(GIGABYTE), 1));
        cargo.kept(kept_item(
            "/Users/someone/.worktrees/x/other/target",
            "a build is running in it",
        ));
        cargo.kept(kept_item(
            "/Users/someone/code/z/target",
            "a build is running in it",
        ));
        let mut worktrees = Outcome::new("worktrees");
        worktrees.moved(moved(worktree, flat(2 * GIGABYTE), 1));
        let outcomes = [cargo, worktrees];
        let idle = plan(
            "claude-sessions",
            Work::Nothing,
            vec![kept_item(
                "/Users/someone/.worktrees/x/.claude/session",
                "an app has it open",
            )],
        );
        let idle = [&idle];
        let report = Report {
            idle: &idle,
            ..report(&taken, &outcomes)
        };
        let kept: Vec<String> = render_plain(&report)
            .into_iter()
            .filter(|line| line.starts_with("  kept"))
            .collect();
        assert_eq!(
            kept,
            ["  kept rust-target ~/code/z/target: a build is running in it"],
            "the plan time, run time and idle items under the worktree went with it"
        );
    }

    #[test]
    fn a_part_move_holds_none_of_its_parts() {
        let parts = Target {
            parts: vec![
                PathBuf::from("/h/target/debug/a"),
                PathBuf::from("/h/target/debug/b"),
            ],
            ..target("/h/target", 2 * GIGABYTE)
        };
        let taken = [plan("rust-target", Work::Trash(vec![parts]), Vec::new())];
        let mut cargo = Outcome::new("rust-target");
        cargo.moved(Moved {
            total: 2,
            ..moved("/h/target", flat(2 * GIGABYTE), 1)
        });
        let outcomes = [cargo];
        let other = plan(
            "deep",
            Work::Trash(vec![target("/h/target/debug/b/x", GIGABYTE)]),
            vec![kept_item("/h/target/debug/a/y", "an app has it open")],
        );
        let left = still_unticked(&[&other], &outcomes, &taken);
        assert_eq!(left.len(), 1, "b may have stayed: {left:#?}");
        assert_eq!(left[0].kept.len(), 1, "a may have stayed");
    }

    #[test]
    fn a_chain_of_three_with_a_part_move_in_the_middle_counts_once() {
        let inner = target("/h/c/b/a", GIGABYTE);
        let middle = Target {
            parts: vec![PathBuf::from("/h/c/b/a"), PathBuf::from("/h/c/b/z")],
            ..target("/h/c/b", 2 * GIGABYTE)
        };
        let taken = [
            plan("inner", Work::Trash(vec![inner]), Vec::new()),
            plan("middle", Work::Trash(vec![middle]), Vec::new()),
            plan(
                "outer",
                Work::Trash(vec![target("/h/c", 5 * GIGABYTE)]),
                Vec::new(),
            ),
        ];
        let mut a = Outcome::new("inner");
        a.moved(moved("/h/c/b/a", flat(GIGABYTE), 1));
        let mut b = Outcome::new("middle");
        b.moved(Moved {
            total: 2,
            ..moved("/h/c/b", flat(2 * GIGABYTE), 1)
        });
        let mut c = Outcome::new("outer");
        c.moved(moved("/h/c", flat(5 * GIGABYTE), 1));
        let mut outcomes = [a, b, c];
        count_once(&mut outcomes, &taken);
        let sizes: Vec<u64> = outcomes
            .iter()
            .map(|outcome| outcome.moved_size().allocated)
            .collect();
        assert_eq!(sizes, [GIGABYTE, 0, 4 * GIGABYTE], "5.0G in all");
    }
}
