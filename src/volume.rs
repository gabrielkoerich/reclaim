//! Free space on the volume of the home folder, and what macOS holds that it can give back.

use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt, path::Path, process::Command};

/**
 * Foundation reports two figures for a volume: the space that is free now, and the space an
 * app gets when it asks for room it needs, which adds what macOS can purge. The difference is
 * the purgeable space Finder counts as available. No C call returns it, so the script asks
 * Foundation through JavaScript for Automation and prints the difference in bytes
 **/
#[cfg(target_os = "macos")]
const PURGEABLE_SCRIPT: &str = r#"function run(argv) {
    ObjC.import("Foundation");
    const important = "NSURLVolumeAvailableCapacityForImportantUsageKey";
    const available = "NSURLVolumeAvailableCapacityKey";
    const url = $.NSURL.fileURLWithPath(argv[0]);
    const values = ObjC.deepUnwrap(url.resourceValuesForKeysError($([important, available]), null));
    return String(Math.max(0, values[important] - values[available]));
}"#;

/// Bytes free for the user on the volume that holds `path`.
#[cfg_attr(
    not(target_os = "macos"),
    expect(
        clippy::useless_conversion,
        reason = "the block count is 32 bits wide on macOS"
    )
)]
pub(crate) fn free_bytes(path: &Path) -> Option<u64> {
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

/// Bytes macOS frees on its own when the volume that holds `path` runs low: caches it owns,
/// evictable iCloud files and local snapshots. `None` when it cannot be read.
#[cfg(target_os = "macos")]
pub(crate) fn purgeable_bytes(path: &Path) -> Option<u64> {
    let output = Command::new("osascript")
        .args(["-l", "JavaScript", "-e", PURGEABLE_SCRIPT])
        .arg(path)
        .output()
        .ok()?;
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn purgeable_bytes(_path: &Path) -> Option<u64> {
    None
}

/// How many Time Machine local snapshots hold data on the boot volume. A snapshot keeps every
/// block that was deleted after it was taken, until macOS removes it.
pub(crate) fn local_snapshots() -> usize {
    let listed = Command::new("tmutil")
        .args(["listlocalsnapshots", "/"])
        .output();
    let Ok(listed) = listed else {
        return 0;
    };
    count_snapshots(&String::from_utf8_lossy(&listed.stdout))
}

/// A dataless snapshot holds no blocks, so it is not counted.
fn count_snapshots(listing: &str) -> usize {
    listing
        .lines()
        .filter(|line| line.starts_with("com.apple.TimeMachine.") && !line.contains("(dataless)"))
        .count()
}

#[cfg(test)]
mod tests {
    use std::env;

    use super::*;

    #[test]
    fn the_volume_of_the_temp_folder_has_free_space() {
        assert!(free_bytes(&env::temp_dir()).is_some_and(|free| free > 0));
        assert_eq!(free_bytes(Path::new("/no/such/folder/reclaim")), None);
    }

    #[test]
    fn only_snapshots_that_hold_data_are_counted() {
        let listing = "Snapshots for disk /:\n\
            com.apple.TimeMachine.2026-12-07-100746.local (dataless)\n\
            com.apple.TimeMachine.2026-12-08-090000.local\n";
        assert_eq!(count_snapshots(listing), 1);
        assert_eq!(count_snapshots(""), 0);
    }
}
