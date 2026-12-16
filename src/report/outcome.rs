//! What each step did when it ran.

use std::path::PathBuf;

use crate::{bin::Left, plan::Kept, size::Size};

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
    /// Files gathered for the Trash that stayed in the state folder.
    left: Option<Left>,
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
    /// The free space on the volume before and after the command, when both could be read.
    pub(crate) free: Option<(u64, u64)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Status {
    Succeeded,
    /// The exit status of a command that ended badly.
    Failed(String),
    /// Why the command could not start.
    NotStarted(String),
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

    pub(crate) fn left(&mut self, left: Left) {
        self.left = Some(left);
    }

    /// Takes `by` out of the size of the move at `index`, for files another step counts.
    pub(crate) fn shrink(&mut self, index: usize, by: Size) {
        if let Some(moved) = self.moved.get_mut(index) {
            moved.size = moved.size.saturating_sub(by);
        }
    }

    /// Whether a target went only in part.
    pub(crate) fn is_partial(&self) -> bool {
        self.moved.iter().any(|moved| moved.items < moved.total)
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn moves(&self) -> &[Moved] {
        &self.moved
    }

    pub(crate) fn command(&self) -> Option<&Ran> {
        self.ran.as_ref()
    }

    pub(crate) fn keeps(&self) -> &[Kept] {
        &self.kept
    }

    pub(crate) fn errors(&self) -> &[String] {
        &self.failed
    }

    pub(crate) fn why_skipped(&self) -> Option<&str> {
        self.skipped.as_deref()
    }

    pub(crate) fn left_behind(&self) -> Option<&Left> {
        self.left.as_ref()
    }

    /// The size of what went to the Trash. A target that went only in part is not counted,
    /// since the plan measured it whole
    pub(crate) fn moved_size(&self) -> Size {
        self.moved
            .iter()
            .filter(|moved| moved.items == moved.total)
            .map(|moved| moved.size)
            .sum()
    }

    /// How many paths went to the Trash.
    pub(crate) fn moved_items(&self) -> usize {
        self.moved.iter().map(|moved| moved.items).sum()
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    const MEGABYTE: u64 = 1024 * 1024;

    fn moved(megabytes: u64, items: usize, total: usize) -> Moved {
        Moved {
            path: PathBuf::from("/x"),
            size: Size {
                allocated: megabytes * MEGABYTE,
                unique: megabytes * MEGABYTE,
                frees: megabytes * MEGABYTE,
            },
            items,
            total,
        }
    }

    #[test]
    fn a_target_moved_in_part_adds_its_items_but_no_size() {
        let mut target = Outcome::new("rust-target");
        target.moved(moved(5, 1, 1));
        target.moved(moved(7, 2, 3));
        assert_eq!(target.moved_size().allocated, 5 * MEGABYTE, "the part");
        assert_eq!(target.moved_items(), 3, "every path that went counts");
    }
}
