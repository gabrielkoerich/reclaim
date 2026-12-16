//! Moves paths to the Trash, many small ones as one folder, and keeps a log of each. Measures
//! and empties the Trash of the user.

#[cfg(target_os = "macos")]
use std::process::Command;
use std::{
    env,
    fs::{self, File},
    io::{self, Write as _},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
#[cfg(not(target_os = "macos"))]
use std::{ffi::OsStr, os::unix::fs::PermissionsExt as _};

#[cfg(target_os = "macos")]
use trash::macos::{DeleteMethod, TrashContextExtMacos};

use crate::{size::Tally, ui};

/// More paths than this go to the Trash as one folder, not as that many loose items.
const BUNDLE_OVER: usize = 50;

/// Where reclaim keeps its log, and gathers a bundle before it goes to the Trash.
const STATE: &str = ".local/state/reclaim";

/// What one call of [`trash`] moved, and the error that stopped it part way.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Trashed<'a> {
    pub(crate) moved: Vec<&'a Path>,
    pub(crate) error: Option<String>,
    /// The bundle that was gathered but did not reach the Trash.
    pub(crate) left: Option<Left>,
}

/// Files gathered into a bundle in the state folder that stayed there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Left {
    pub(crate) bundle: PathBuf,
    pub(crate) files: usize,
}

/// Moves `paths` to the Trash for the step called `name`, and logs each one that went.
pub(crate) fn trash<'a>(home: &Path, name: &str, paths: &[&'a Path]) -> Trashed<'a> {
    let trashed = if paths.len() > BUNDLE_OVER {
        trash_bundle(home, name, paths)
    } else {
        trash_each(paths, move_to_trash)
    };
    log(home, &trashed.moved);
    trashed
}

/// Gathers the paths into one folder and moves that to the Trash. When the gather stops part
/// way, what it gathered still goes.
fn trash_bundle<'a>(home: &Path, name: &str, paths: &[&'a Path]) -> Trashed<'a> {
    let (bundle, gathered, error) = gather(home, name, paths);
    if fs::symlink_metadata(&bundle).is_err() {
        return Trashed {
            moved: Vec::new(),
            error,
            left: None,
        };
    }
    match move_to_trash(&[&bundle]) {
        Ok(()) => Trashed {
            moved: paths.get(..gathered).unwrap_or_default().to_vec(),
            error,
            left: None,
        },
        Err(trash_error) => {
            // The report names the files left in the bundle, from `left`
            let error = match error {
                Some(error) => format!("{error}. {trash_error}"),
                None => trash_error,
            };
            Trashed {
                moved: Vec::new(),
                error: Some(error),
                left: Some(Left {
                    bundle,
                    files: gathered,
                }),
            }
        }
    }
}

/// Moves the paths with `mover`. When it fails part way, the paths that are gone count as moved.
fn trash_each<'a>(
    paths: &[&'a Path],
    mover: impl FnOnce(&[&Path]) -> Result<(), String>,
) -> Trashed<'a> {
    match mover(paths) {
        Ok(()) => Trashed {
            moved: paths.to_vec(),
            error: None,
            left: None,
        },
        Err(error) => Trashed {
            moved: paths
                .iter()
                .copied()
                .filter(|path| fs::symlink_metadata(path).is_err())
                .collect(),
            error: Some(error),
            left: None,
        },
    }
}

/**
 * Thousands of old session files would land in the Trash as thousands of loose items, each moved
 * by its own call. They are renamed into one folder first, under the path they had below the home
 * folder, so the Trash gets one item that still shows where each file was. A rename stays on the
 * volume, so it is as cheap as the move to the Trash. Returns the folder, how many of the paths,
 * in order, are in it, and the error that stopped the gather
 **/
fn gather(home: &Path, name: &str, paths: &[&Path]) -> (PathBuf, usize, Option<String>) {
    let now = SystemTime::now();
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let bundle = home
        .join(STATE)
        .join(format!("reclaim {name} {} {seconds}", ui::date(Some(now))));
    for (moved, path) in paths.iter().enumerate() {
        let Ok(below_home) = path.strip_prefix(home) else {
            let error = format!("{} is outside the home folder", path.display());
            return (bundle, moved, Some(error));
        };
        let place = bundle.join(below_home);
        let renamed = place
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::rename(path, &place));
        if let Err(error) = renamed {
            let error = format!("could not move {}: {error}", path.display());
            return (bundle, moved, Some(error));
        }
    }
    (bundle, paths.len(), None)
}

#[cfg(target_os = "macos")]
fn move_to_trash(paths: &[&Path]) -> Result<(), String> {
    // Finder is the default and needs automation permission, the file manager does not
    let mut context = trash::TrashContext::default();
    context.set_delete_method(DeleteMethod::NsFileManager);
    context.delete_all(paths).map_err(|error| error.to_string())
}

/// The freedesktop Trash: the home Trash, or `.Trash-$uid` at the top of another mount.
#[cfg(not(target_os = "macos"))]
fn move_to_trash(paths: &[&Path]) -> Result<(), String> {
    trash::delete_all(paths).map_err(|error| error.to_string())
}

/// The folder of the user's Trash.
#[cfg(target_os = "macos")]
pub(crate) fn folder(home: &Path) -> PathBuf {
    home.join(".Trash")
}

/// The folder of the user's Trash, where the trash crate puts what it moves.
#[cfg(not(target_os = "macos"))]
pub(crate) fn folder(home: &Path) -> PathBuf {
    folder_in(home, env::var_os("XDG_DATA_HOME").as_deref())
}

/// The home Trash of the freedesktop spec. The trash crate takes any `XDG_DATA_HOME` that is set,
/// so this does too, to measure the folder it writes
#[cfg(not(target_os = "macos"))]
fn folder_in(home: &Path, xdg_data_home: Option<&OsStr>) -> PathBuf {
    match xdg_data_home.filter(|data| !data.is_empty()) {
        Some(data) => Path::new(data).join("Trash"),
        None => home.join(".local/share/Trash"),
    }
}

/// Where the items of the Trash are, one entry per item.
fn items_folder(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        folder(home)
    } else {
        folder(home).join("files")
    }
}

/// How many items the Trash holds.
pub(crate) fn items(home: &Path) -> usize {
    fs::read_dir(items_folder(home)).map_or(0, Iterator::count)
}

/// What the items in the Trash take, as `du` counts them. `None` when it cannot be listed, as
/// macOS refuses without Full Disk Access. A Trash that was never made holds nothing.
pub(crate) fn size(home: &Path) -> Option<u64> {
    let folder = folder(home);
    let parts = if cfg!(target_os = "macos") {
        vec![folder]
    } else {
        vec![folder.join("files"), folder.join("info")]
    };
    let mut tally = Tally::default();
    for part in parts {
        match fs::read_dir(&part) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    tally.merge(Tally::of(&entry.path()));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(tally.size().allocated)
}

/// Whether no desktop runs, so no file manager ever empties the Trash.
pub(crate) fn is_headless() -> bool {
    !cfg!(target_os = "macos")
        && ["DISPLAY", "WAYLAND_DISPLAY", "XDG_CURRENT_DESKTOP"]
            .iter()
            .all(|name| env::var_os(name).is_none_or(|value| value.is_empty()))
}

/// Empties the Trash through Finder.
#[cfg(target_os = "macos")]
pub(crate) fn empty(_home: &Path) -> Result<(), String> {
    let script = r#"tell application "Finder" to empty trash"#;
    let status = Command::new("osascript")
        .args(["-e", script])
        .status()
        .map_err(|error| error.to_string())?;
    if !status.success() {
        return Err(format!("Finder: {status}"));
    }
    Ok(())
}

/// Empties the home Trash: every item, its info file and the cache of folder sizes. The Trash of
/// other mounts stays.
#[cfg(not(target_os = "macos"))]
pub(crate) fn empty(home: &Path) -> Result<(), String> {
    let folder = folder(home);
    for part in ["files", "info"] {
        let entries = match fs::read_dir(folder.join(part)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("{}: {error}", folder.join(part).display())),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            purge(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        }
    }
    match fs::remove_file(folder.join("directorysizes")) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.to_string()),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Deletes `path` for good without following symlinks. A read-only folder, such as one of the Go
/// module cache, is made writable first, as Finder does.
#[cfg(not(target_os = "macos"))]
fn purge(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return fs::remove_file(path);
    }
    let mode = metadata.permissions().mode();
    if mode & 0o700 != 0o700 {
        fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))?;
    }
    for entry in fs::read_dir(path)? {
        purge(&entry?.path())?;
    }
    fs::remove_dir(path)
}

/// Appends the paths to `trashed.log` in the state folder, to trace a mistake.
fn log(home: &Path, paths: &[&Path]) {
    if paths.is_empty() {
        return;
    }
    let folder = home.join(STATE);
    let today = ui::date(Some(SystemTime::now()));
    let written = fs::create_dir_all(&folder).and_then(|()| {
        let mut log = File::options()
            .create(true)
            .append(true)
            .open(folder.join("trashed.log"))?;
        // One write, so steps that run at once never mix their lines
        let mut lines = String::new();
        for path in paths {
            lines.push_str(&today);
            lines.push('\t');
            lines.push_str(&path.display().to_string());
            lines.push('\n');
        }
        log.write_all(lines.as_bytes())
    });
    if let Err(error) = written {
        ui::note(&format!(
            "could not write the log of trashed paths: {error}"
        ));
    }
}

#[cfg(test)]
mod tests {
    #[cfg(not(target_os = "macos"))]
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn many_files_are_gathered_under_the_path_they_had() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let files: Vec<PathBuf> = (0..3)
            .map(|index| home.join(format!(".agent/sessions/day-{index}/log.jsonl")))
            .collect();
        for file in &files {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "session").unwrap();
        }
        let paths: Vec<&Path> = files.iter().map(|file| &**file).collect();

        let (bundle, gathered, error) = gather(&home, "sessions", &paths);
        assert_eq!((gathered, error), (3, None));
        assert!(bundle.starts_with(home.join(STATE)), "{}", bundle.display());
        for index in 0..3 {
            let place = bundle.join(format!(".agent/sessions/day-{index}/log.jsonl"));
            assert_eq!(fs::read_to_string(place).unwrap(), "session");
        }
        assert!(
            files.iter().all(|file| !file.exists()),
            "a file was copied, not moved"
        );
    }

    #[test]
    fn a_failed_gather_counts_what_it_moved() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let first = home.join(".agent/one");
        fs::create_dir_all(first.parent().unwrap()).unwrap();
        fs::write(&first, "kept").unwrap();
        let missing = home.join(".agent/missing");

        let (bundle, gathered, error) = gather(&home, "sessions", &[&first, &missing]);
        assert_eq!(gathered, 1, "the first file moved");
        assert!(bundle.join(".agent/one").exists(), "{}", bundle.display());
        let error = error.unwrap();
        assert!(error.contains("missing"), "{error}");
    }

    #[test]
    fn a_move_that_fails_part_way_counts_what_went() {
        let folder = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = (0..3)
            .map(|index| folder.path().join(format!("{index}")))
            .collect();
        for path in &paths {
            fs::write(path, "x").unwrap();
        }
        let paths: Vec<&Path> = paths.iter().map(|path| &**path).collect();
        let away = folder.path().join("away");
        // Moves the first path, then fails as the Trash can
        let trashed = trash_each(&paths, |paths| {
            fs::rename(paths[0], &away).unwrap();
            Err("the volume has no Trash".to_owned())
        });
        assert_eq!(trashed.moved, [paths[0]]);
        assert_eq!(trashed.error.as_deref(), Some("the volume has no Trash"));
        assert_eq!(trash_each(&paths[1..], |_| Ok(())).moved, &paths[1..]);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn the_trash_follows_xdg_data_home() {
        let home = Path::new("/home/someone");
        assert_eq!(
            folder_in(home, None),
            Path::new("/home/someone/.local/share/Trash")
        );
        assert_eq!(
            folder_in(home, Some(OsStr::new(""))),
            Path::new("/home/someone/.local/share/Trash")
        );
        assert_eq!(
            folder_in(home, Some(OsStr::new("/data"))),
            Path::new("/data/Trash")
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn purge_deletes_read_only_folders_and_not_what_a_link_points_to() {
        let root = tempfile::tempdir().unwrap();
        let kept = root.path().join("kept");
        fs::create_dir_all(&kept).unwrap();
        fs::write(kept.join("file"), "stays").unwrap();
        let item = root.path().join("item");
        fs::create_dir_all(item.join("mod/pkg")).unwrap();
        fs::write(item.join("mod/pkg/go.mod"), "module x").unwrap();
        symlink(&kept, item.join("link")).unwrap();
        for folder in ["mod/pkg", "mod"] {
            fs::set_permissions(item.join(folder), fs::Permissions::from_mode(0o555)).unwrap();
        }

        purge(&item).unwrap();
        assert!(!item.exists(), "the item is gone");
        assert_eq!(fs::read_to_string(kept.join("file")).unwrap(), "stays");
    }

    #[test]
    fn the_log_lists_every_path() {
        let home = tempfile::tempdir().unwrap();
        log(home.path(), &[Path::new("/a/one"), Path::new("/a/two")]);
        let written = fs::read_to_string(home.path().join(STATE).join("trashed.log")).unwrap();
        let paths: Vec<&str> = written
            .lines()
            .filter_map(|line| line.split('\t').nth(1))
            .collect();
        assert_eq!(paths, ["/a/one", "/a/two"]);
    }
}
