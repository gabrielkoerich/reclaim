//! Build output of cargo: finds target folders and what in them no recent build used.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt as _},
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::Deserialize;

use crate::size;

/// How many folders below a root are searched for a target folder.
const SEARCH_DEPTH: usize = 6;

/// How many folders below a target folder are searched for a profile folder, such as
/// `debug` or `aarch64-apple-darwin/release`.
const PROFILE_DEPTH: usize = 5;

/// Cargo writes this file into every target folder, and names itself in it.
const TAG: &str = "CACHEDIR.TAG";

/// The first line of every cache tag, from the specification at bford.info/cachedir.
const SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

/// Cargo holds one of these in a profile folder while it builds there.
const LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

/// What may go from one target folder.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Sweep {
    /// No build since the cutoff compiled anything in it, so all of it may go.
    Whole,
    /// What no build since the cutoff compiled or depends on. Empty when all of it is in use.
    Parts(Vec<PathBuf>),
    /// A build is running in it.
    Building,
    /// It has no layout this module knows, so only its age can say whether it is in use.
    Unknown,
}

/// The fields of a fingerprint file that the sweep reads. Each dependency is its package id,
/// its name, whether it is public and the fingerprint hash it had when this unit was compiled.
#[derive(Debug, Deserialize)]
struct Fingerprint {
    deps: Vec<(u64, String, bool, u64)>,
}

/// One compilation of one crate with one set of features and flags.
#[derive(Debug)]
struct Unit {
    /// The fingerprint folder first: without it cargo builds the unit again, so a move that
    /// stops halfway leaves output cargo ignores, never a fingerprint with no output.
    paths: Vec<PathBuf>,
    /// The hash in the names of its files in `deps`, in the layout that has that folder.
    tag: Option<String>,
    /// When it was last compiled. Cargo touches nothing when it reuses a unit.
    compiled: Option<SystemTime>,
    hashes: Vec<u64>,
    deps: Vec<u64>,
}

/// The cargo target folders under the roots, searched a few levels down. A target folder is
/// not searched for more of them.
pub(crate) fn targets(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut pending: Vec<(PathBuf, usize)> = roots.iter().map(|root| (root.clone(), 0)).collect();
    while let Some((folder, depth)) = pending.pop() {
        if is_target(&folder) {
            found.push(folder);
            continue;
        }
        if depth == SEARCH_DEPTH {
            continue;
        }
        pending.extend(
            folders(&folder)
                .into_iter()
                .filter(|inner| !inner.ends_with(".git") && !inner.ends_with("node_modules"))
                .map(|inner| (inner, depth + 1)),
        );
    }
    found.sort();
    found
}

/// Sorts what is in a target folder into what recent builds use and what may go.
pub(crate) fn sweep(target: &Path, cutoff: SystemTime) -> Sweep {
    let profiles = profiles(target);
    if profiles.iter().any(|profile| is_locked(profile)) {
        return Sweep::Building;
    }

    // A build for another target links proc macros and build scripts from the host profile,
    // so the units of every profile are read before any is judged
    let mut all: Vec<(usize, Unit)> = Vec::new();
    for (index, profile) in profiles.iter().enumerate() {
        let Some(units) = units(profile) else {
            return Sweep::Unknown;
        };
        all.extend(units.into_iter().map(|unit| (index, unit)));
    }
    let (owners, units): (Vec<usize>, Vec<Unit>) = all.into_iter().unzip();
    let known = !units.is_empty();
    let live = live(&units, cutoff);
    let mut in_use = live.contains(&true);

    let mut parts: Vec<PathBuf> = Vec::new();
    for (index, profile) in profiles.iter().enumerate() {
        let mut dead_tags: HashSet<&str> = HashSet::new();
        let dead = units
            .iter()
            .zip(&live)
            .zip(&owners)
            .filter(|((_, live), owner)| !**live && **owner == index);
        for ((unit, _), _) in dead {
            parts.extend(unit.paths.iter().cloned());
            dead_tags.extend(unit.tag.as_deref());
        }
        // Rust names every file of a unit after the hash of the unit
        parts.extend(
            entries(&profile.join("deps"))
                .into_iter()
                .filter(|path| tag_of(path).is_some_and(|tag| dead_tags.contains(tag))),
        );
        // The incremental cache of a crate has a hash of its own. A compile rewrites it, and a
        // crate that was not compiled since the cutoff gains little from it
        for cache in folders(&profile.join("incremental")) {
            if newest_file(&cache).is_some_and(|newest| newest >= cutoff) {
                in_use = true;
            } else {
                parts.push(cache);
            }
        }
    }

    // Bench baselines, test data and packaged crates are no units, yet a recent one is in use
    let is_untouched = || newest_file(target).is_none_or(|newest| newest < cutoff);
    match (known, in_use) {
        (false, _) => Sweep::Unknown,
        (true, false) if is_untouched() => Sweep::Whole,
        (true, _) => Sweep::Parts(parts),
    }
}

/// Whether cargo is building in the target folder right now.
pub(crate) fn is_building(target: &Path) -> bool {
    profiles(target).iter().any(|profile| is_locked(profile))
}

/// Whether cargo made the folder for its build output.
pub(crate) fn is_target(folder: &Path) -> bool {
    fs::read_to_string(folder.join(TAG))
        .is_ok_and(|tag| tag.starts_with(SIGNATURE) && tag.contains("created by cargo"))
}

/// The folders in `folder` on its filesystem, without symlinks and evicted iCloud folders.
pub(crate) fn folders(folder: &Path) -> Vec<PathBuf> {
    let Some(device) = size::device(folder) else {
        return Vec::new();
    };
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .metadata()
                .is_ok_and(|metadata| size::may_enter(&metadata, device))
        })
        .map(|entry| entry.path())
        .collect()
}

fn entries(folder: &Path) -> Vec<PathBuf> {
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect()
}

/// The folders cargo builds one profile in. Each has a lock file.
fn profiles(target: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut pending: Vec<(PathBuf, usize)> = vec![(target.to_path_buf(), 0)];
    while let Some((folder, depth)) = pending.pop() {
        if folder.join(LOCKS[0]).is_file() {
            found.push(folder);
        } else if depth < PROFILE_DEPTH {
            pending.extend(folders(&folder).into_iter().map(|inner| (inner, depth + 1)));
        }
    }
    found
}

/// Whether another process holds a lock of the profile folder.
fn is_locked(profile: &Path) -> bool {
    LOCKS.iter().any(|name| {
        let Ok(lock) = File::open(profile.join(name)) else {
            return false;
        };
        // SAFETY: the descriptor is open for as long as `lock` lives, and flock keeps no pointer
        let status = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        // Closing the file releases a lock that was taken
        status != 0 && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock
    })
}

/// The units of a profile folder, in both layouts cargo has used. `None` when a fingerprint
/// cannot be read, since then what depends on what is not known.
fn units(profile: &Path) -> Option<Vec<Unit>> {
    let mut units: Vec<Unit> = Vec::new();

    // Until cargo 1.9x: .fingerprint/<crate>-<hash>, with the output in build/ and deps/
    for fingerprint in folders(&profile.join(".fingerprint")) {
        let name = fingerprint.file_name()?.to_str()?.to_owned();
        let script = profile.join("build").join(&name);
        let mut unit = read_unit(&fingerprint)?;
        unit.tag = tag_of(&fingerprint).map(str::to_owned);
        unit.paths.push(fingerprint);
        if script.is_dir() {
            unit.paths.push(script);
        }
        units.push(unit);
    }

    // After: build/<crate>/<hash>, with the fingerprint and the output inside
    for package in folders(&profile.join("build")) {
        for folder in folders(&package) {
            let fingerprint = folder.join("fingerprint");
            if !is_hash(folder.file_name()?.to_str()?) || !fingerprint.is_dir() {
                continue;
            }
            let mut unit = read_unit(&fingerprint)?;
            unit.paths.push(folder);
            units.push(unit);
        }
    }
    Some(units)
}

/// Reads when a unit was compiled, its own hashes and the hashes of what it was compiled with.
fn read_unit(fingerprint: &Path) -> Option<Unit> {
    let mut unit = Unit {
        paths: Vec::new(),
        tag: None,
        compiled: None,
        hashes: Vec::new(),
        deps: Vec::new(),
    };
    for file in entries(fingerprint) {
        let modified = fs::symlink_metadata(&file).and_then(|metadata| metadata.modified());
        unit.compiled = unit.compiled.max(modified.ok());
        if file.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let parsed: Fingerprint = serde_json::from_str(&fs::read_to_string(&file).ok()?).ok()?;
        unit.deps.extend(parsed.deps.iter().map(|dep| dep.3));
        // Beside x.json, the file x holds the hash of this unit as sixteen hex digits. It is
        // empty when the compile failed or was stopped, and then nothing was compiled with it
        let own = fs::read_to_string(file.with_extension("")).ok()?;
        if !own.trim().is_empty() {
            let bytes = u64::from_str_radix(own.trim(), 16).ok()?;
            unit.hashes.push(bytes.swap_bytes());
        }
    }
    Some(unit)
}

/// Marks each unit compiled since the cutoff, and every unit one of those was compiled with.
fn live(units: &[Unit], cutoff: SystemTime) -> Vec<bool> {
    let mut by_hash: HashMap<u64, usize> = HashMap::new();
    for (index, unit) in units.iter().enumerate() {
        by_hash.extend(unit.hashes.iter().map(|hash| (*hash, index)));
    }
    let mut live: Vec<bool> = units
        .iter()
        .map(|unit| unit.compiled.is_none_or(|compiled| compiled >= cutoff))
        .collect();
    let mut pending: Vec<usize> = (0..units.len()).filter(|index| live[*index]).collect();
    while let Some(index) = pending.pop() {
        for dep in &units[index].deps {
            if let Some(&needed) = by_hash.get(dep)
                && !live[needed]
            {
                live[needed] = true;
                pending.push(needed);
            }
        }
    }
    live
}

fn is_hash(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The unit hash in a name such as `libserde-1a2b3c4d5e6f7a8b.rlib` or `serde-1a2b3c4d5e6f7a8b`.
fn tag_of(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    let stem = name.split('.').next()?;
    let (_, tag) = stem.rsplit_once('-')?;
    is_hash(tag).then_some(tag)
}

/// When the newest regular file under `folder` was modified. A folder's own date is left out:
/// copying a target folder for a new worktree resets those and keeps the dates of the files.
fn newest_file(folder: &Path) -> Option<SystemTime> {
    let device = size::device(folder)?;
    let mut newest: Option<SystemTime> = None;
    let mut pending: Vec<PathBuf> = vec![folder.to_path_buf()];
    while let Some(current) = pending.pop() {
        for entry in fs::read_dir(&current).into_iter().flatten().flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            // Listing an evicted iCloud folder downloads it, its own date still counts. A mount
            // is not listed either, and as what is in it is unknown it counts as changed now
            if size::may_enter(&metadata, device) {
                pending.push(entry.path());
            } else if metadata.is_dir() && metadata.dev() != device {
                newest = newest.max(Some(SystemTime::now()));
            } else {
                newest = newest.max(metadata.modified().ok());
            }
        }
    }
    newest
}

#[cfg(test)]
mod tests {
    use std::{slice, time::Duration};

    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    const CARGO_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";

    fn write(path: &Path, text: &str, days_old: u32, now: SystemTime) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(now - DAY * days_old)
            .unwrap();
    }

    /// Writes the fingerprint of a unit: its hash, and the hashes of the units it depends on.
    fn fingerprint(folder: &Path, hash: u64, deps: &[u64], days_old: u32, now: SystemTime) {
        let deps: Vec<String> = deps
            .iter()
            .map(|dep| format!("[1,\"dep\",false,{dep}]"))
            .collect();
        let json = format!("{{\"rustc\":1,\"deps\":[{}]}}", deps.join(","));
        write(&folder.join("lib-x.json"), &json, days_old, now);
        let hex = format!("{:016x}", hash.swap_bytes());
        write(&folder.join("lib-x"), &hex, days_old, now);
        write(&folder.join("invoked.timestamp"), "", days_old, now);
    }

    fn target(root: &Path) -> PathBuf {
        let target = root.join("project/target");
        write(&target.join(TAG), CARGO_TAG, 0, SystemTime::now());
        target
    }

    fn sorted(sweep: Sweep) -> Vec<PathBuf> {
        let Sweep::Parts(mut parts) = sweep else {
            panic!("expected parts, got {sweep:?}");
        };
        parts.sort();
        parts
    }

    #[test]
    fn the_old_layout_loses_units_no_recent_build_used() {
        let root = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let target = target(root.path());
        let debug = target.join("debug");
        write(&debug.join(".cargo-lock"), "", 0, now);
        let unit = |name: &str| debug.join(".fingerprint").join(name);

        // app was compiled today with an old serde, which stays. The other serde is not used
        fingerprint(&unit("app-aaaaaaaaaaaaaaaa"), 1, &[2], 0, now);
        fingerprint(&unit("serde-bbbbbbbbbbbbbbbb"), 2, &[], 60, now);
        fingerprint(&unit("serde-cccccccccccccccc"), 3, &[], 60, now);
        write(
            &debug.join("deps/libserde-bbbbbbbbbbbbbbbb.rlib"),
            "",
            60,
            now,
        );
        write(
            &debug.join("deps/libserde-cccccccccccccccc.rlib"),
            "",
            60,
            now,
        );
        write(
            &debug.join("deps/serde-cccccccccccccccc.1x.rcgu.o"),
            "",
            60,
            now,
        );
        write(
            &debug.join("build/serde-cccccccccccccccc/out/x"),
            "",
            60,
            now,
        );
        write(
            &debug.join("incremental/app-1abc/s-1/query-cache.bin"),
            "",
            0,
            now,
        );
        write(
            &debug.join("incremental/old-2abc/s-1/query-cache.bin"),
            "",
            60,
            now,
        );
        write(&debug.join("app"), "", 0, now);

        assert_eq!(
            sorted(sweep(&target, now - DAY * 14)),
            [
                unit("serde-cccccccccccccccc"),
                debug.join("build/serde-cccccccccccccccc"),
                debug.join("deps/libserde-cccccccccccccccc.rlib"),
                debug.join("deps/serde-cccccccccccccccc.1x.rcgu.o"),
                debug.join("incremental/old-2abc"),
            ]
        );
    }

    #[test]
    fn the_new_layout_loses_units_no_recent_build_used() {
        let root = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let target = target(root.path());
        let release = target.join("aarch64-apple-darwin/release");
        write(&release.join(".cargo-lock"), "", 0, now);
        let unit = |name: &str| release.join("build").join(name);

        fingerprint(&unit("app/aaaaaaaaaaaaaaaa/fingerprint"), 1, &[2], 0, now);
        fingerprint(&unit("serde/bbbbbbbbbbbbbbbb/fingerprint"), 2, &[], 60, now);
        fingerprint(&unit("serde/cccccccccccccccc/fingerprint"), 3, &[], 60, now);
        write(
            &unit("serde/cccccccccccccccc/out/libserde.rlib"),
            "",
            60,
            now,
        );

        assert_eq!(
            sorted(sweep(&target, now - DAY * 14)),
            [unit("serde/cccccccccccccccc")]
        );
    }

    #[test]
    fn a_folder_no_build_touched_goes_whole_and_an_unreadable_one_is_unknown() {
        let root = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let target = target(root.path());
        let debug = target.join("debug");
        write(&target.join(TAG), CARGO_TAG, 60, now);
        write(&debug.join(".cargo-lock"), "", 60, now);
        assert_eq!(
            sweep(&target, now - DAY * 14),
            Sweep::Unknown,
            "no units to judge by"
        );

        let unit = debug.join(".fingerprint/app-aaaaaaaaaaaaaaaa");
        fingerprint(&unit, 1, &[], 60, now);
        assert_eq!(sweep(&target, now - DAY * 14), Sweep::Whole);
        assert_eq!(sweep(&target, now - DAY * 90), Sweep::Parts(Vec::new()));

        // A recent bench baseline keeps the folder, the old unit still goes
        write(&target.join("criterion/base/estimates.json"), "", 0, now);
        assert_eq!(
            sorted(sweep(&target, now - DAY * 14)),
            slice::from_ref(&unit)
        );
        fs::remove_dir_all(target.join("criterion")).unwrap();

        write(&unit.join("lib-x.json"), "not json", 60, now);
        assert_eq!(sweep(&target, now - DAY * 14), Sweep::Unknown);
    }

    #[test]
    fn a_build_for_another_target_keeps_the_host_units_it_uses() {
        let root = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let target = target(root.path());
        let host = target.join("debug");
        let wasm = target.join("wasm32-unknown-unknown/debug");
        write(&host.join(".cargo-lock"), "", 0, now);
        write(&wasm.join(".cargo-lock"), "", 0, now);

        // app for wasm was compiled today with serde_derive, which lives in the host profile
        fingerprint(
            &wasm.join(".fingerprint/app-aaaaaaaaaaaaaaaa"),
            1,
            &[2],
            0,
            now,
        );
        let derive = host.join(".fingerprint/serde_derive-bbbbbbbbbbbbbbbb");
        fingerprint(&derive, 2, &[], 60, now);
        let unused = host.join(".fingerprint/old-cccccccccccccccc");
        fingerprint(&unused, 3, &[], 60, now);

        assert_eq!(sorted(sweep(&target, now - DAY * 14)), [unused]);
    }

    #[test]
    fn a_running_build_is_seen_by_its_lock() {
        let root = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let target = target(root.path());
        let lock = target.join("debug/.cargo-lock");
        write(&lock, "", 0, now);
        fingerprint(
            &target.join("debug/.fingerprint/app-aaaaaaaaaaaaaaaa"),
            1,
            &[],
            60,
            now,
        );
        assert!(!is_building(&target), "nothing holds the lock");

        let held = File::open(&lock).unwrap();
        // SAFETY: the descriptor is open for as long as `held` lives
        let status = unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_SH) };
        assert_eq!(status, 0, "the test could not take the lock");
        assert!(is_building(&target), "a held lock is a build");
        assert_eq!(sweep(&target, now - DAY * 14), Sweep::Building);
    }

    #[test]
    fn targets_are_found_by_their_tag_and_not_searched() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let now = SystemTime::now();
        let real = target(&root);
        write(
            &real.join("debug/nested/target/CACHEDIR.TAG"),
            CARGO_TAG,
            0,
            now,
        );
        write(&root.join("docs/target/chapter.md"), "", 0, now);
        let other = format!("{SIGNATURE}\n# made by another tool\n");
        write(&root.join("other/target/CACHEDIR.TAG"), &other, 0, now);
        write(
            &root.join("note/target/CACHEDIR.TAG"),
            "created by cargo",
            0,
            now,
        );
        write(
            &root.join(".hidden/x/target/CACHEDIR.TAG"),
            CARGO_TAG,
            0,
            now,
        );
        write(
            &root.join("node_modules/x/target/CACHEDIR.TAG"),
            CARGO_TAG,
            0,
            now,
        );

        assert_eq!(
            targets(slice::from_ref(&root)),
            [root.join(".hidden/x/target"), real]
        );
    }
}
