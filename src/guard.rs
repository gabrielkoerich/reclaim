//! The one place that decides whether a path may go to the Trash.

use std::path::{Path, PathBuf};

/// Folders under the home folder that hold what cannot be made again. Nothing inside them goes.
pub(crate) const PERSONAL: [&str; 17] = [
    "Documents",
    "Desktop",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
    ".ssh",
    ".gnupg",
    ".password-store",
    ".aws",
    ".kube",
    "Library/Keychains",
    "Library/Mail",
    "Library/Messages",
    "Library/Mobile Documents",
    "Library/CloudStorage",
    "Library/Application Support/MobileSync",
];

/// What kind of thing a path is, which decides the rules it must pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Matched by a pattern of a step.
    Files,
    /// A git worktree that git already judged clean and landed. It may sit anywhere under home.
    Worktree,
}

#[derive(Debug, Clone)]
pub(crate) struct Guard {
    /// Resolved, so a resolved path can be compared with it.
    home: PathBuf,
    /// Where the user is, resolved. A folder that holds it stays.
    here: Option<PathBuf>,
    /// Folders the user protects. Nothing in them goes, and no folder that holds one.
    protected: Vec<PathBuf>,
}

impl Guard {
    pub(crate) fn new(home: PathBuf, here: Option<PathBuf>) -> Self {
        Self {
            home,
            here,
            protected: Vec::new(),
        }
    }

    /// Adds the user's protected folders, written as `~/Vault`, as a full path, or as a glob
    /// such as `~/work/*/data`. A glob protects the folders it matches when reclaim starts.
    pub(crate) fn protecting(mut self, folders: &[String]) -> Self {
        for folder in folders {
            // A folder protects all that is in it, so a trailing /** says nothing more
            let folder = folder.strip_suffix("/**").unwrap_or(folder);
            let folder = match folder.strip_prefix("~/") {
                Some(rest) => self.home.join(rest),
                None => PathBuf::from(folder),
            };
            let is_glob = folder
                .to_str()
                .is_some_and(|text| text.contains(['*', '?', '[']));
            // The literal path stays too, so a name such as `[2024] Trip` or a broken pattern
            // still protects the folder it names
            let mut matched: Vec<PathBuf> = match folder.to_str() {
                Some(pattern) if is_glob => glob::glob(pattern)
                    .map(|paths| paths.flatten().collect())
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            matched.push(folder);
            for folder in matched {
                // Resolved when it exists, so a path reached through a symlink still matches
                self.protected.push(folder.canonicalize().unwrap_or(folder));
            }
        }
        self
    }

    pub(crate) fn protected(&self) -> &[PathBuf] {
        &self.protected
    }

    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    /// Why `path` must stay, or `None` when it may go to the Trash.
    pub(crate) fn refusal(&self, path: &Path, kind: Kind) -> Option<&'static str> {
        let has_parent_step = path.components().any(|part| part.as_os_str() == "..");
        let Ok(inside) = path.strip_prefix(&self.home) else {
            return Some("it is outside the home folder");
        };
        if has_parent_step {
            return Some("its path climbs out with ..");
        }
        if inside.components().count() < 2 {
            return Some("it is the home folder or a top-level folder of it");
        }

        // A symlinked folder on the way can lead anywhere, the resolved parent says where
        let resolved = path.parent().and_then(|parent| parent.canonicalize().ok());
        let Some(resolved) = resolved else {
            return Some("its folder cannot be resolved");
        };
        if !resolved.starts_with(&self.home) || resolved == self.home {
            return Some("a symlink leads it outside the home folder");
        }

        if self
            .here
            .as_deref()
            .is_some_and(|here| here.starts_with(path))
        {
            return Some("the current folder is inside it");
        }
        let real = path.file_name().map(|name| resolved.join(name));
        let is_protected = self.protected.iter().any(|folder| {
            let inside_it = |path: &Path| path.starts_with(folder) || folder.starts_with(path);
            inside_it(path) || real.as_deref().is_some_and(inside_it)
        });
        if is_protected {
            return Some("it is protected in your steps file");
        }
        if kind == Kind::Worktree {
            return None;
        }

        let resolved_inside = resolved.strip_prefix(&self.home).unwrap_or(inside);
        let is_personal = PERSONAL
            .iter()
            .any(|folder| inside.starts_with(folder) || resolved_inside.starts_with(folder));
        if is_personal {
            return Some("it is in a folder of personal data");
        }
        if path.join(".git").exists() {
            return Some("it is a git checkout");
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;

    /// A home folder with a cache folder, inside a folder that stands for the rest of the disk.
    fn home() -> (tempfile::TempDir, Guard) {
        let disk = tempfile::tempdir().unwrap();
        let home = disk.path().canonicalize().unwrap().join("home");
        fs::create_dir_all(home.join(".cache/tool/data")).unwrap();
        fs::create_dir_all(home.join("Documents/taxes")).unwrap();
        (disk, Guard::new(home, None))
    }

    #[test]
    fn a_cache_folder_two_levels_down_may_go() {
        let (_disk, guard) = home();
        let cache = guard.home().join(".cache/tool");
        assert_eq!(guard.refusal(&cache, Kind::Files), None);
        assert_eq!(guard.refusal(&cache.join("data"), Kind::Files), None);
    }

    #[test]
    fn the_home_folder_and_its_top_level_stay() {
        let (_disk, guard) = home();
        let home = guard.home().to_path_buf();
        for path in [home.clone(), home.join(".cache"), home.join("Documents")] {
            assert!(
                guard.refusal(&path, Kind::Files).is_some(),
                "{} may go",
                path.display()
            );
        }
    }

    #[test]
    fn nothing_outside_home_goes() {
        let (disk, guard) = home();
        let outside = disk.path().canonicalize().unwrap().join("other/place");
        fs::create_dir_all(&outside).unwrap();
        assert!(guard.refusal(&outside, Kind::Files).is_some());
        assert!(
            guard
                .refusal(Path::new("relative/path"), Kind::Files)
                .is_some()
        );
        let climbing = guard.home().join(".cache/../../other/place");
        assert!(guard.refusal(&climbing, Kind::Files).is_some());
    }

    #[test]
    fn a_symlinked_folder_cannot_lead_outside() {
        let (disk, guard) = home();
        let outside = disk.path().canonicalize().unwrap().join("other");
        fs::create_dir_all(outside.join("precious")).unwrap();
        symlink(&outside, guard.home().join(".cache/link")).unwrap();

        let through = guard.home().join(".cache/link/precious");
        assert!(
            through.exists(),
            "the test path must exist through the link"
        );
        assert_eq!(
            guard.refusal(&through, Kind::Files),
            Some("a symlink leads it outside the home folder")
        );
        // The link itself is only a link, trashing it leaves the folder it points to
        assert_eq!(
            guard.refusal(&guard.home().join(".cache/link"), Kind::Files),
            None
        );
    }

    #[test]
    fn personal_folders_stay_even_through_a_symlink() {
        let (_disk, guard) = home();
        let taxes = guard.home().join("Documents/taxes");
        assert_eq!(
            guard.refusal(&taxes, Kind::Files),
            Some("it is in a folder of personal data")
        );
        symlink(
            guard.home().join("Documents"),
            guard.home().join(".cache/docs"),
        )
        .unwrap();
        let through = guard.home().join(".cache/docs/taxes");
        assert_eq!(
            guard.refusal(&through, Kind::Files),
            Some("it is in a folder of personal data")
        );
    }

    #[test]
    fn a_protected_folder_keeps_what_is_in_it_and_what_holds_it() {
        let (_disk, guard) = home();
        let home = guard.home().to_path_buf();
        fs::create_dir_all(home.join("work/client/repo")).unwrap();
        fs::create_dir_all(home.join("work/other")).unwrap();
        symlink(home.join("work/client"), home.join(".cache/client")).unwrap();
        let protect = ["~/work/client".to_owned(), "~/.cache/tool/data".to_owned()];
        let guard = guard.protecting(&protect);
        let why = Some("it is protected in your steps file");

        for kind in [Kind::Files, Kind::Worktree] {
            assert_eq!(guard.refusal(&home.join("work/client/repo"), kind), why);
            assert_eq!(guard.refusal(&home.join("work/client"), kind), why);
            assert_eq!(
                guard.refusal(&home.join(".cache/client/repo"), kind),
                why,
                "by symlink"
            );
            assert_eq!(
                guard.refusal(&home.join(".cache/tool"), kind),
                why,
                "it holds one"
            );
            assert_eq!(guard.refusal(&home.join("work/other"), kind), None);
        }
    }

    #[test]
    fn a_glob_protects_every_folder_it_matches() {
        let (_disk, guard) = home();
        let home = guard.home().to_path_buf();
        for folder in [
            "work/a/data/raw",
            "work/b/data",
            "work/b/cache",
            "vision/sets/one",
        ] {
            fs::create_dir_all(home.join(folder)).unwrap();
        }
        let protect = ["~/work/*/data".to_owned(), "~/vision/**".to_owned()];
        let guard = guard.protecting(&protect);
        let why = Some("it is protected in your steps file");

        assert_eq!(
            guard.refusal(&home.join("work/a/data/raw"), Kind::Files),
            why
        );
        assert_eq!(guard.refusal(&home.join("work/b/data"), Kind::Files), why);
        assert_eq!(guard.refusal(&home.join("work/b"), Kind::Files), why);
        assert_eq!(guard.refusal(&home.join("work/b/cache"), Kind::Files), None);
        assert_eq!(
            guard.refusal(&home.join("vision/sets/one"), Kind::Files),
            why
        );
    }

    #[test]
    fn a_bracket_in_a_name_or_a_broken_pattern_still_protects_the_folder() {
        let (_disk, guard) = home();
        let home = guard.home().to_path_buf();
        fs::create_dir_all(home.join("media/[2024] Trip/raw")).unwrap();
        fs::create_dir_all(home.join("vault[/keys")).unwrap();
        let protect = ["~/media/[2024] Trip".to_owned(), "~/vault[".to_owned()];
        let guard = guard.protecting(&protect);
        let why = Some("it is protected in your steps file");

        assert_eq!(
            guard.refusal(&home.join("media/[2024] Trip/raw"), Kind::Files),
            why
        );
        assert_eq!(guard.refusal(&home.join("vault[/keys"), Kind::Files), why);
    }

    #[test]
    fn a_git_checkout_stays_unless_git_judged_the_worktree() {
        let (_disk, guard) = home();
        let checkout = guard.home().join("code/project");
        fs::create_dir_all(checkout.join(".git")).unwrap();
        assert_eq!(
            guard.refusal(&checkout, Kind::Files),
            Some("it is a git checkout")
        );
        assert_eq!(guard.refusal(&checkout, Kind::Worktree), None);
    }

    #[test]
    fn a_worktree_may_sit_in_documents_but_never_at_the_top_level() {
        let (_disk, guard) = home();
        let worktree = guard.home().join("Documents/taxes");
        assert_eq!(guard.refusal(&worktree, Kind::Worktree), None);
        assert!(
            guard
                .refusal(&guard.home().join("Documents"), Kind::Worktree)
                .is_some()
        );
    }

    #[test]
    fn the_folder_the_user_is_in_stays() {
        let (_disk, guard) = home();
        let here = guard.home().join(".cache/tool/data");
        let guard = Guard::new(guard.home().to_path_buf(), Some(here));
        assert_eq!(
            guard.refusal(&guard.home().join(".cache/tool"), Kind::Files),
            Some("the current folder is inside it")
        );
        assert_eq!(
            guard.refusal(&guard.home().join(".cache/tool"), Kind::Worktree),
            Some("the current folder is inside it")
        );
    }
}
