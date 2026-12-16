//! The one place that decides whether a path may go to the Trash.

use std::{
    fs,
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
};

use crate::{
    bin,
    config::{self, expand},
};

/// Folders under the home folder that hold what cannot be made again. Nothing inside them goes,
/// and no folder that holds one.
pub(crate) const PERSONAL: [&str; 32] = [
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
    ".local/share/keyrings",
    ".local/share/kwalletd",
    ".local/share/evolution",
    ".config/google-chrome",
    ".config/BraveSoftware",
    ".config/chromium",
    ".config/mozilla",
    ".mozilla",
    ".thunderbird",
    ".var/app",
    "Dropbox",
    "Nextcloud",
    "pCloudDrive",
    "OneDrive",
    "Insync",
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
    /// The folders of [`PERSONAL`] and the XDG user dirs, as full paths.
    personal: Vec<PathBuf>,
    /// The XDG user dirs that are not in [`PERSONAL`], such as a translated `~/Documentos`.
    user_dirs: Vec<PathBuf>,
    /// The Trash, which only `--empty-trash` empties.
    trash: Vec<PathBuf>,
}

impl Guard {
    pub(crate) fn new(home: PathBuf, here: Option<PathBuf>) -> Self {
        let personal = PERSONAL.iter().map(|folder| home.join(folder)).collect();
        let mut trash = vec![bin::folder(&home), home.join(".local/share/Trash")];
        trash.dedup();
        Self {
            here,
            protected: Vec::new(),
            personal,
            user_dirs: Vec::new(),
            trash,
            home,
        }
    }

    /// Adds the XDG user dirs from `user-dirs.dirs` in `config_home` or `~/.config`. Their names
    /// are translated, as `~/Documentos`, so they are read, not listed.
    pub(crate) fn with_user_dirs(mut self, config_home: Option<&Path>) -> Self {
        let config_home = config_home
            .filter(|folder| folder.is_absolute())
            .map_or_else(|| self.home.join(".config"), Path::to_path_buf);
        let Ok(text) = fs::read_to_string(config_home.join("user-dirs.dirs")) else {
            return self;
        };
        for folder in user_dirs(&text, &self.home) {
            // Both forms, as home may be reached through a link, as /home is on Silverblue
            let canonical = folder.canonicalize().ok();
            let forms = [Some(folder), canonical];
            if !forms
                .iter()
                .flatten()
                .any(|form| is_under(form, &self.home))
            {
                continue;
            }
            // A canonical form that is home or outside it, as of a link to home, would guard all
            let [written, canonical] = forms;
            let canonical = canonical.filter(|form| is_under(form, &self.home));
            for form in [written, canonical].into_iter().flatten() {
                if self.personal.contains(&form) {
                    continue;
                }

                if is_under(&form, &self.home) && !self.user_dirs.contains(&form) {
                    self.user_dirs.push(form.clone());
                }
                self.personal.push(form);
            }
        }
        self
    }

    /// Adds the user's protected folders, written as `~/Vault`, as a full path, or as a glob
    /// such as `~/work/*/data`. A glob protects the folders it matches when reclaim starts.
    pub(crate) fn protecting(mut self, folders: &[String]) -> Self {
        for folder in folders {
            // A folder protects all that is in it, so a trailing /** says nothing more
            let written = folder.strip_suffix("/**").unwrap_or(folder);
            let folder = expand(written, &self.home);
            // The literal path stays too, so a name such as `[2024] Trip` or a broken pattern
            // still protects the folder it names
            let mut matched: Vec<PathBuf> = match config::glob(written, &self.home) {
                Some(pattern) if pattern.contains(['*', '?', '[']) => glob::glob(&pattern)
                    .map(|paths| paths.flatten().collect())
                    .unwrap_or_default(),
                _ => Vec::new(),
            };
            matched.extend(folder);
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

    pub(crate) fn user_dirs(&self) -> &[PathBuf] {
        &self.user_dirs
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
            .is_some_and(|here| folded(here).starts_with(folded(path)))
        {
            return Some("the current folder is inside it");
        }
        // A symlink goes as the link, so its name is kept as written, with the case folded
        let real = path.file_name().map(|name| resolved.join(name));
        let mut paths: Vec<PathBuf> = [Some(path), real.as_deref()]
            .into_iter()
            .flatten()
            .map(folded)
            .collect();
        paths.extend(on_disk(path, &resolved).iter().map(|path| folded(path)));
        let is_in = |folders: &[PathBuf]| {
            folders
                .iter()
                .map(|folder| folded(folder))
                .any(|folder| paths.iter().any(|path| path.starts_with(&folder)))
        };
        let holds = |folders: &[PathBuf]| {
            folders
                .iter()
                .map(|folder| folded(folder))
                .any(|folder| paths.iter().any(|path| folder.starts_with(path)))
        };
        if is_in(&self.protected) || holds(&self.protected) {
            return Some("it is protected in your steps file");
        }
        if is_in(&self.trash) || holds(&self.trash) {
            return Some("it is the Trash, is in it or holds it, only --empty-trash empties it");
        }
        if kind == Kind::Worktree {
            return None;
        }

        if is_in(&self.personal) {
            return Some("it is in a folder of personal data");
        }
        if holds(&self.personal) {
            return Some("it holds a folder of personal data");
        }
        if path.join(".git").exists() {
            return Some("it is a git checkout");
        }
        None
    }
}

/**
 * The names `path` has on disk, under its resolved parent. A macOS volume finds `Cafe\u{301}` for
 * `Café` and `STRASSE` for `Straße`, which folding cannot match, and the name it stores is the one
 * the guard knows. A symlink goes as the link, so its name is the entry of its parent with the same
 * inode. Empty when the path does not exist
 **/
fn on_disk(path: &Path, resolved: &Path) -> Vec<PathBuf> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Vec::new();
    };
    if !metadata.file_type().is_symlink() {
        return path.canonicalize().into_iter().collect();
    }

    let Ok(entries) = fs::read_dir(resolved) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            fs::symlink_metadata(entry.path())
                .is_ok_and(|found| found.dev() == metadata.dev() && found.ino() == metadata.ino())
        })
        .map(|entry| resolved.join(entry.file_name()))
        .collect()
}

/**
 * A path as the guard compares it. A macOS volume ignores case unless it was made case-sensitive,
 * so `~/Library/mobile documents` is iCloud Drive. Folding on a case-sensitive volume only keeps
 * more
 **/
fn folded(path: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

/**
 * The folders of an XDG `user-dirs.dirs`, written as `XDG_DOCUMENTS_DIR="$HOME/Documentos"`. The
 * spec allows only a path under `$HOME/` or an absolute one, and xdg-user-dirs quotes with `"` and
 * escapes with `\`. Where each folder is under home is decided by the caller
 **/
fn user_dirs(text: &str, home: &Path) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if line.starts_with('#') || !key.starts_with("XDG_") || !key.ends_with("_DIR") {
            continue;
        }

        let Some(value) = unquoted(value.trim()) else {
            continue;
        };
        let folder = match value.strip_prefix("$HOME") {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                home.join(rest.trim_start_matches('/'))
            }
            Some(_) => continue,
            None => PathBuf::from(value),
        };
        if folder.is_absolute() && !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders
}

/// A value in double quotes with `\` escapes, in single quotes as it is, or bare. `None` when a
/// quote is not closed.
fn unquoted(value: &str) -> Option<String> {
    if let Some(inner) = value.strip_prefix('\'') {
        return inner.split_once('\'').map(|(inner, _)| inner.to_owned());
    }

    let Some(inner) = value.strip_prefix('"') else {
        return Some(value.to_owned());
    };
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(next) = chars.next() {
        match next {
            '"' => return Some(out),
            '\\' => out.push(chars.next()?),
            other => out.push(other),
        }
    }
    None
}

/// Whether `folder` is inside `home` and not `home` itself, with no `..` in it.
fn is_under(folder: &Path, home: &Path) -> bool {
    folder.starts_with(home)
        && folder.components().count() > home.components().count()
        && !folder.components().any(|part| part.as_os_str() == "..")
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
    fn keyrings_browser_profiles_app_data_and_sync_folders_stay() {
        let (_disk, guard) = home();
        let home = guard.home().to_path_buf();
        for folder in [
            ".local/share/keyrings/login.keyring",
            ".mozilla/firefox/abc.default",
            ".thunderbird/abc.default",
            ".var/app/org.gimp.GIMP/cache",
            "Dropbox/photos",
            "Nextcloud/notes",
            "pCloudDrive/x",
            "OneDrive/x",
            "Insync/x",
        ] {
            fs::create_dir_all(home.join(folder)).unwrap();
            assert_eq!(
                guard.refusal(&home.join(folder), Kind::Files),
                Some("it is in a folder of personal data"),
                "{folder}"
            );
        }
        assert!(
            guard
                .refusal(&home.join(".local/share"), Kind::Files)
                .is_some()
        );
        assert_eq!(
            guard.refusal(&home.join(".local/share/opencode"), Kind::Files),
            None
        );
    }

    #[test]
    fn the_trash_stays_and_so_does_a_folder_that_holds_it() {
        let (_disk, guard) = home();
        let home = guard.home().to_path_buf();
        fs::create_dir_all(home.join(".local/share/Trash/files/old")).unwrap();
        fs::create_dir_all(home.join(".Trash/item")).unwrap();
        let why = Some("it is the Trash, is in it or holds it, only --empty-trash empties it");
        for kind in [Kind::Files, Kind::Worktree] {
            for folder in [".local/share/Trash", ".local/share/Trash/files/old"] {
                assert_eq!(guard.refusal(&home.join(folder), kind), why, "{folder}");
            }
        }
        assert_eq!(guard.refusal(&home.join(".local/share"), Kind::Files), why);
        assert_eq!(
            guard
                .refusal(&home.join(".Trash/item"), Kind::Files)
                .is_some(),
            cfg!(target_os = "macos"),
            "the Trash of macOS"
        );
    }

    #[test]
    fn user_dirs_are_read_with_their_translated_names() {
        let home = Path::new("/home/someone");
        let text = r#"
# This file is written by xdg-user-dirs-update
XDG_DESKTOP_DIR="$HOME/"
XDG_DOCUMENTS_DIR="$HOME/Documentos"
XDG_DOWNLOAD_DIR="$HOME/Transferências"
XDG_MUSIC_DIR="/home/someone/Música"
XDG_PICTURES_DIR="$HOME/../other"
XDG_VIDEOS_DIR="/srv/videos"
XDG_TEMPLATES_DIR="$HOMEX/x"
# XDG_PUBLICSHARE_DIR="$HOME/Público"
OTHER="$HOME/x"
XDG_PUBLICSHARE_DIR = '$HOME/Público'
XDG_TEMPLATES_DIR="$HOME/Modelos \"novos\""
XDG_BROKEN_DIR="$HOME/open
relative_DIR=x
XDG_RELATIVE_DIR="rel/x"
"#;
        let folders = user_dirs(text, home);
        assert_eq!(
            folders,
            [
                home.to_path_buf(),
                home.join("Documentos"),
                home.join("Transferências"),
                home.join("Música"),
                home.join("../other"),
                PathBuf::from("/srv/videos"),
                home.join("Público"),
                home.join("Modelos \"novos\""),
            ]
        );
        let under: Vec<&PathBuf> = folders
            .iter()
            .filter(|folder| is_under(folder, home))
            .collect();
        assert_eq!(under.len(), 5, "home, .. and /srv are left out: {under:?}");
    }

    #[test]
    fn a_user_dir_that_links_to_home_does_not_guard_all_of_home() {
        let (_disk, guard) = home();
        let home = guard.home().to_path_buf();
        symlink(&home, home.join("Desk")).unwrap();
        fs::create_dir_all(home.join("xdg")).unwrap();
        fs::write(
            home.join("xdg/user-dirs.dirs"),
            "XDG_DESKTOP_DIR=\"$HOME/Desk\"\n",
        )
        .unwrap();
        let guard = guard.with_user_dirs(Some(&home.join("xdg")));
        assert_eq!(guard.user_dirs(), [home.join("Desk")]);
        assert_eq!(guard.refusal(&home.join(".cache/tool"), Kind::Files), None);
    }

    #[test]
    fn a_user_dir_written_through_a_linked_home_stays() {
        let (disk, guard) = home();
        let home = guard.home().to_path_buf();
        let linked = disk.path().canonicalize().unwrap().join("linked-home");
        symlink(&home, &linked).unwrap();
        fs::create_dir_all(home.join("Arquivos/Fotos/2024")).unwrap();
        fs::create_dir_all(home.join("xdg")).unwrap();
        let dirs = format!("XDG_PICTURES_DIR=\"{}/Arquivos/Fotos\"\n", linked.display());
        fs::write(home.join("xdg/user-dirs.dirs"), dirs).unwrap();
        let guard = guard.with_user_dirs(Some(&home.join("xdg")));
        assert_eq!(guard.user_dirs(), [home.join("Arquivos/Fotos")]);
        assert_eq!(
            guard.refusal(&home.join("Arquivos/Fotos/2024"), Kind::Files),
            Some("it is in a folder of personal data")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_path_in_another_normalization_or_full_case_folding_is_the_same_folder_on_macos() {
        let (_disk, guard) = home();
        let home = guard.home().to_path_buf();
        for folder in [
            "Fotos/Caf\u{e9}/2024",
            "work/Stra\u{df}e/notes",
            "Arquivos/data",
        ] {
            fs::create_dir_all(home.join(folder)).unwrap();
        }
        symlink(
            home.join("Arquivos/data"),
            home.join("Arquivos/M\u{fa}sica"),
        )
        .unwrap();
        fs::create_dir_all(home.join("xdg")).unwrap();
        let dirs = "XDG_MUSIC_DIR=\"$HOME/Arquivos/M\u{fa}sica\"\n";
        fs::write(home.join("xdg/user-dirs.dirs"), dirs).unwrap();
        let protect = [
            "~/Fotos/Caf\u{e9}".to_owned(),
            "~/work/Stra\u{df}e".to_owned(),
        ];
        let guard = guard
            .with_user_dirs(Some(&home.join("xdg")))
            .protecting(&protect);
        let protected = Some("it is protected in your steps file");
        let cases = [
            ("Fotos/Cafe\u{301}", protected),
            ("Fotos/Cafe\u{301}/2024", protected),
            ("work/STRASSE", protected),
            ("work/STRASSE/notes", protected),
            // The link itself, written in NFD, is the user dir
            (
                "Arquivos/Mu\u{301}sica",
                Some("it is in a folder of personal data"),
            ),
        ];
        for (path, why) in cases {
            assert!(
                home.join(path).exists(),
                "{path} must exist through the volume"
            );
            assert_eq!(guard.refusal(&home.join(path), Kind::Files), why, "{path}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_path_written_in_another_case_is_the_same_folder_on_macos() {
        let (_disk, guard) = home();
        let home = guard.home().to_path_buf();
        for folder in [
            "Library/Mobile Documents/com~apple~CloudDocs",
            "Library/Application Support/MobileSync/Backup",
            "work/Secret/keys",
            ".local/share/Trash/files",
        ] {
            fs::create_dir_all(home.join(folder)).unwrap();
        }
        let guard = guard.protecting(&["~/work/Secret".to_owned()]);
        let cases = [
            (
                "Library/mobile documents",
                "it is in a folder of personal data",
            ),
            (
                "library/Mobile Documents/com~apple~CloudDocs",
                "it is in a folder of personal data",
            ),
            (
                "Library/application support",
                "it holds a folder of personal data",
            ),
            ("work/secret", "it is protected in your steps file"),
            ("work/SECRET/keys", "it is protected in your steps file"),
            (
                ".local/share/trash",
                "it is the Trash, is in it or holds it, only --empty-trash empties it",
            ),
        ];
        for (path, why) in cases {
            assert_eq!(
                guard.refusal(&home.join(path), Kind::Files),
                Some(why),
                "{path}"
            );
        }
    }

    #[test]
    fn a_translated_user_dir_stays_and_is_listed() {
        let (_disk, guard) = home();
        let home = guard.home().to_path_buf();
        fs::create_dir_all(home.join("Arquivos/Pessoal/Documentos/notas")).unwrap();
        fs::create_dir_all(home.join("xdg")).unwrap();
        let dirs = "XDG_DOCUMENTS_DIR=\"$HOME/Arquivos/Pessoal/Documentos\"\nXDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n";
        fs::write(home.join("xdg/user-dirs.dirs"), dirs).unwrap();
        let guard = guard.with_user_dirs(Some(&home.join("xdg")));
        assert_eq!(
            guard.user_dirs(),
            [home.join("Arquivos/Pessoal/Documentos")]
        );
        assert_eq!(
            guard.refusal(&home.join("Arquivos/Pessoal/Documentos/notas"), Kind::Files),
            Some("it is in a folder of personal data")
        );
        assert_eq!(
            guard.refusal(&home.join("Arquivos/Pessoal/Documentos"), Kind::Files),
            Some("it is in a folder of personal data")
        );
        assert_eq!(
            guard.refusal(&home.join("Arquivos/Pessoal"), Kind::Files),
            Some("it holds a folder of personal data")
        );
        assert_eq!(
            guard.refusal(&home.join("Arquivos/other"), Kind::Files),
            None
        );

        let unread = Guard::new(home, None).with_user_dirs(Some(Path::new("relative")));
        assert_eq!(
            unread.user_dirs(),
            [] as [PathBuf; 0],
            "~/.config has no file"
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
