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

/// Moves `paths` to the Trash for the step called `name`, and logs each of them.
pub(crate) fn trash(home: &Path, name: &str, paths: &[&Path]) -> Result<(), String> {
    if paths.len() > BUNDLE_OVER {
        let bundle = gather(home, name, paths)?;
        move_to_trash(&[&bundle])?;
    } else {
        move_to_trash(paths)?;
    }
    log(home, paths);
    Ok(())
}

/**
 * Thousands of old session files would land in the Trash as thousands of loose items, each moved
 * by its own call. They are renamed into one folder first, under the path they had below the home
 * folder, so the Trash gets one item that still shows where each file was. A rename stays on the
 * volume, so it is as cheap as the move to the Trash. When one fails, the files moved so far stay
 * in the folder, and the error says where it is
 **/
fn gather(home: &Path, name: &str, paths: &[&Path]) -> Result<PathBuf, String> {
    let now = SystemTime::now();
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let bundle = home
        .join(STATE)
        .join(format!("reclaim {name} {} {seconds}", ui::date(Some(now))));
    for (moved, path) in paths.iter().enumerate() {
        let below_home = path
            .strip_prefix(home)
            .map_err(|_| format!("{} is outside the home folder", path.display()))?;
        let place = bundle.join(below_home);
        let renamed = place
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::rename(path, &place));
        if let Err(error) = renamed {
            return Err(format!(
                "could not move {}: {error}. {moved} files are already in {}",
                path.display(),
                bundle.display()
            ));
        }
    }
    Ok(bundle)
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

        let bundle = gather(&home, "sessions", &paths).unwrap();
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
    fn a_failed_move_says_where_the_others_went() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let first = home.join(".agent/one");
        fs::create_dir_all(first.parent().unwrap()).unwrap();
        fs::write(&first, "kept").unwrap();
        let missing = home.join(".agent/missing");

        let error = gather(&home, "sessions", &[&first, &missing]).unwrap_err();
        assert!(error.contains("1 files are already in"), "{error}");
        assert!(error.contains("missing"), "{error}");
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
