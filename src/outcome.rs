//! What each step did when it ran, and the line that sums them up.

use std::path::PathBuf;

use crate::{plan::Kept, size::Size, ui::Paint};

/// What one step did when it ran.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Outcome {
    name: String,
    /// What went to the Trash, one entry per target of the plan.
    moved: Vec<Moved>,
    ran: Option<Ran>,
    /// What the step left alone at run time, with the reason.
    kept: Vec<Kept>,
    /// A move to the Trash or a `git worktree prune` that failed, with the error.
    failed: Vec<String>,
    /// Why the step did nothing, when its check no longer passed.
    skipped: Option<String>,
}

/// A target of the plan that went to the Trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Moved {
    pub(crate) path: PathBuf,
    /// The size the plan measured.
    pub(crate) size: Size,
    /// How many paths went: one for a whole target, the count of its parts otherwise.
    pub(crate) items: usize,
    /// How many paths the plan had for the target. Fewer went when a move failed part way.
    pub(crate) total: usize,
}

/// A command that ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ran {
    pub(crate) command: String,
    pub(crate) status: Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status {
    Succeeded,
    /// The exit status, or why the command could not start.
    Failed(String),
}

impl Outcome {
    pub(crate) fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            ..Self::default()
        }
    }

    pub(crate) fn moved(&mut self, moved: Moved) {
        self.moved.push(moved);
    }

    pub(crate) fn ran(&mut self, ran: Ran) {
        self.ran = Some(ran);
    }

    pub(crate) fn kept(&mut self, kept: Kept) {
        self.kept.push(kept);
    }

    pub(crate) fn failed(&mut self, error: String) {
        self.failed.push(error);
    }

    pub(crate) fn skipped(&mut self, why: String) {
        self.skipped = Some(why);
    }

    /// The size of what went to the Trash. A target that went only in part is not counted,
    /// since the plan measured it whole
    fn moved_size(&self) -> Size {
        self.moved
            .iter()
            .filter(|moved| moved.items == moved.total)
            .map(|moved| moved.size)
            .sum()
    }

    /// How many things failed: moves, prunes and the command.
    fn failures(&self) -> usize {
        let command = self
            .ran
            .as_ref()
            .is_some_and(|ran| matches!(ran.status, Status::Failed(_)));
        self.failed.len() + usize::from(command)
    }

    /// One line on what all the steps did, such as `moved 3.1G to the Trash from 2 steps, ran 1
    /// command, kept 2 items`.
    pub(crate) fn tally(outcomes: &[Self], paint: Paint) -> String {
        let moved: Vec<&Self> = outcomes
            .iter()
            .filter(|outcome| !outcome.moved.is_empty())
            .collect();
        let mut parts: Vec<String> = Vec::new();
        if !moved.is_empty() {
            let size: Size = moved.iter().map(|outcome| outcome.moved_size()).sum();
            parts.push(format!(
                "moved {} to the Trash from {}",
                paint.size(size),
                count(moved.len(), "step", "steps")
            ));
        }
        let commands = outcomes
            .iter()
            .filter(|outcome| outcome.ran.is_some())
            .count();
        if commands > 0 {
            parts.push(format!("ran {}", count(commands, "command", "commands")));
        }
        let kept: usize = outcomes.iter().map(|outcome| outcome.kept.len()).sum();
        if kept > 0 {
            parts.push(format!("kept {}", count(kept, "item", "items")));
        }
        let skipped: Vec<&str> = outcomes
            .iter()
            .filter(|outcome| outcome.skipped.is_some())
            .map(|outcome| outcome.name.as_str())
            .collect();
        if !skipped.is_empty() {
            parts.push(format!("skipped {}", skipped.join(", ")));
        }
        let failed: usize = outcomes.iter().map(Self::failures).sum();
        if failed > 0 {
            let steps: Vec<&str> = outcomes
                .iter()
                .filter(|outcome| outcome.failures() > 0)
                .map(|outcome| outcome.name.as_str())
                .collect();
            parts.push(paint.red(&format!("{failed} failed in {}", steps.join(", "))));
        }
        if parts.is_empty() {
            return "nothing changed".to_owned();
        }
        parts.join(", ")
    }
}

fn count(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Color;

    const MEGABYTE: u64 = 1024 * 1024;

    fn moved(megabytes: u64) -> Moved {
        Moved {
            path: PathBuf::from("/x"),
            size: Size {
                allocated: megabytes * MEGABYTE,
                unique: megabytes * MEGABYTE,
                frees: megabytes * MEGABYTE,
            },
            items: 1,
            total: 1,
        }
    }

    fn ran(status: Status) -> Ran {
        Ran {
            command: "true".to_owned(),
            status,
        }
    }

    #[test]
    fn the_tally_sums_every_step() {
        let mut caches = Outcome::new("caches");
        caches.moved(moved(1));
        caches.moved(moved(2));
        let mut target = Outcome::new("rust-target");
        target.moved(moved(1));
        target.kept(Kept {
            path: PathBuf::from("/t"),
            why: "a build is running in it".to_owned(),
        });
        let mut uv = Outcome::new("uv");
        uv.ran(ran(Status::Succeeded));
        let mut brew = Outcome::new("brew");
        brew.ran(ran(Status::Failed("exit status: 1".to_owned())));
        brew.failed("git worktree prune in ~/x".to_owned());
        let mut brave = Outcome::new("brave");
        brave.skipped("Brave is open".to_owned());
        assert_eq!(
            Outcome::tally(&[caches, target, uv, brew, brave], Paint(Color::Off)),
            "moved 4.0M to the Trash from 2 steps, ran 2 commands, kept 1 item, skipped brave, \
             2 failed in brew"
        );
    }

    #[test]
    fn a_target_moved_in_part_adds_no_size() {
        let mut target = Outcome::new("rust-target");
        target.moved(moved(5));
        target.moved(Moved {
            items: 1,
            total: 3,
            ..moved(7)
        });
        target.failed("the volume has no Trash".to_owned());
        assert_eq!(
            Outcome::tally(&[target], Paint(Color::Off)),
            "moved 5.0M to the Trash from 1 step, 1 failed in rust-target"
        );
    }

    #[test]
    fn a_run_that_did_nothing_says_so() {
        let quiet = Outcome::new("uv");
        assert_eq!(
            Outcome::tally(&[quiet], Paint(Color::Off)),
            "nothing changed"
        );
        assert_eq!(Outcome::tally(&[], Paint(Color::Off)), "nothing changed");
    }
}
