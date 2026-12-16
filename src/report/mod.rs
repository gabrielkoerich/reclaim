//! The report printed at the end of a run: what was cleaned, what is in the Trash, and what
//! was not cleaned.

pub(crate) mod outcome;

use std::path::Path;

use self::outcome::{Outcome, Status};
use crate::{
    plan::{Kept, Plan, Work},
    size::Human,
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
    /// The plans with work that the user did not tick.
    pub(crate) unticked: &'a [&'a Plan],
    /// The plans with nothing to do or skipped.
    pub(crate) idle: &'a [&'a Plan],
    /// The steps that did not apply at all.
    pub(crate) quiet: &'a [String],
    /// The size of the Trash after the run, `None` when it cannot be read.
    pub(crate) trash: Option<u64>,
    pub(crate) emptied: bool,
    /// The free space before and after the run.
    pub(crate) free: (Option<u64>, Option<u64>),
}

/// One line of a section: a name, a figure, and what follows them.
struct Line {
    name: String,
    figure: String,
    detail: String,
}

/// The lines of the report.
pub(crate) fn render(report: &Report<'_>, home: &Path, paint: Paint) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(paint.title("Cleaned"));
    lines.extend(cleaned(report.outcomes, paint));
    lines.push(paint.title("In the Trash"));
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
            let detail = if size.is_mostly_shared() {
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
    let holds = match report.trash {
        Some(bytes) => format!(
            "The Trash holds {} now.",
            paint.yellow(&Human(bytes).to_string())
        ),
        None => "~/.Trash could not be read.".to_owned(),
    };
    let comes_back = if report.emptied {
        "It was emptied, so the space is back."
    } else {
        "The space comes back only when it is emptied, or pass --empty-trash."
    };
    lines.push(format!("  {holds} {comes_back}"));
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
    for plan in report.idle {
        lines.extend(kept(&plan.step.name, &plan.kept, home, paint));
    }
    for outcome in report.outcomes {
        let name = outcome.name();
        let planned = report
            .taken
            .iter()
            .find(|plan| plan.step.name == name)
            .map(|plan| plan.kept.as_slice())
            .unwrap_or_default();
        let every: Vec<Kept> = planned.iter().chain(outcome.keeps()).cloned().collect();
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
            trash: Some(5 * GIGABYTE),
            emptied: false,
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
            Vec::new(),
        );
        let nothing = plan("bun", Work::Nothing, Vec::new());
        let brave = plan(
            "brave",
            Work::Skipped("Brave is open".to_owned()),
            Vec::new(),
        );
        let unticked = [&sessions];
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
                "  The Trash holds 5.0G now. The space comes back only when it is emptied, \
                 or pass --empty-trash.",
                "Not cleaned",
                "  claude-sessions  not ticked  2.0G",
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
            trash: None,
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
            emptied: true,
            trash: Some(0),
            ..report(&taken, &outcomes)
        };
        let lines = render_plain(&report);
        for expected in [
            "  claude-sessions  1.0G",
            "  claude-sessions  121 items  1.0G",
            "  The Trash holds 0B now. It was emptied, so the space is back.",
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
}
