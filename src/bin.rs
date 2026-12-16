//! Moves paths to the Trash, many small ones as one folder, and keeps a log of each.

use std::{
    fs::{self, File},
    io::Write as _,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(target_os = "macos")]
use trash::macos::{DeleteMethod, TrashContextExtMacos};

use crate::ui;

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
            let left = format!(
                "{trash_error}, {gathered} files are left in {}",
                bundle.display()
            );
            let error = match error {
                Some(error) => format!("{error}. {left}"),
                None => left,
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

#[cfg(not(target_os = "macos"))]
fn move_to_trash(_paths: &[&Path]) -> Result<(), String> {
    Err("the Trash is only supported on macOS for now".to_owned())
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
