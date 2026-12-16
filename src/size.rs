//! Disk usage of files and trees, counting the blocks that copy-on-write clones share once.

use std::{
    collections::{HashMap, HashSet},
    fmt, fs,
    iter::Sum,
    ops::AddAssign,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
    thread,
    time::SystemTime,
};
#[cfg(target_os = "macos")]
use std::{
    ffi::CString,
    mem::MaybeUninit,
    os::{macos::fs::MetadataExt as _, unix::ffi::OsStrExt},
};

use crate::secrets;

/// Bytes in one block as `st_blocks` counts them.
const BLOCK: u64 = 512;

/// More walkers than this stop helping, the volume is the limit.
const MAX_WALKERS: usize = 8;

/// Disk usage of a file or a tree, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Size {
    /// Blocks allocated, the figure `du` prints. Every clone counts in full.
    pub(crate) allocated: u64,
    /// The same, with blocks that clones inside the tree share counted once.
    pub(crate) unique: u64,
    /// What removing the tree gives back: blocks shared with a file outside it stay.
    pub(crate) frees: u64,
}

impl Size {
    /// Whether removing the tree frees clearly less than `du` says.
    pub(crate) fn is_mostly_shared(self) -> bool {
        self.frees.saturating_mul(100) < self.allocated.saturating_mul(95)
    }

    /// Each figure less the same figure of `other`, never below zero.
    pub(crate) fn saturating_sub(self, other: Self) -> Self {
        Self {
            allocated: self.allocated.saturating_sub(other.allocated),
            unique: self.unique.saturating_sub(other.unique),
            frees: self.frees.saturating_sub(other.frees),
        }
    }
}

impl AddAssign for Size {
    fn add_assign(&mut self, other: Self) {
        self.allocated += other.allocated;
        self.unique += other.unique;
        self.frees += other.frees;
    }
}

impl Sum for Size {
    fn sum<I: Iterator<Item = Self>>(sizes: I) -> Self {
        let mut total = Self::default();
        for size in sizes {
            total += size;
        }
        total
    }
}

/// A byte count with one decimal and a binary unit, such as `97.4M`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Human(pub(crate) u64);

impl fmt::Display for Human {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
        let mut unit = 0;
        let mut scale: u64 = 1;
        while self.0 / scale >= 1024 && unit < UNITS.len() - 1 {
            scale *= 1024;
            unit += 1;
        }
        let text = if unit == 0 {
            format!("{}B", self.0)
        } else {
            let tenths = (self.0.saturating_mul(10) + scale / 2) / scale;
            format!("{}.{}{}", tenths / 10, tenths % 10, UNITS[unit])
        };
        f.pad(&text)
    }
}

/// Parses a size such as `500M` or `1.5G`, or a plain byte count.
pub(crate) fn parse(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, scale) = match text.chars().last()?.to_ascii_uppercase() {
        'K' => (&text[..text.len() - 1], 1024_u64),
        'M' => (&text[..text.len() - 1], 1024_u64.pow(2)),
        'G' => (&text[..text.len() - 1], 1024_u64.pow(3)),
        'T' => (&text[..text.len() - 1], 1024_u64.pow(4)),
        _ => (text, 1),
    };
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    let whole: u64 = whole.parse().ok()?;
    let tenths: u64 = match fraction.chars().next() {
        Some(digit) => u64::from(digit.to_digit(10)?),
        None => 0,
    };
    whole.checked_mul(scale)?.checked_add(tenths * (scale / 10))
}

/// What the file system says about a file that is, or was, one side of a clone.
#[derive(Debug, Clone, Copy)]
struct Cloned {
    /// Shared by every clone of one file, until a clone is written to.
    family: u64,
    /// How many files are in the family, on the whole volume.
    references: u32,
    /// Bytes nothing else references.
    private: u64,
}

#[derive(Debug, Clone, Copy)]
struct Family {
    seen: u32,
    references: u32,
    shared: u64,
}

/// A running count for one or more trees. Merge two to count what they share once.
#[derive(Debug, Default)]
pub(crate) struct Tally {
    allocated: u64,
    private: u64,
    families: HashMap<u64, Family>,
    newest: Option<SystemTime>,
    secret: Option<PathBuf>,
}

impl Tally {
    /// Measures `path` without following symlinks. An entry that cannot be read counts as zero.
    pub(crate) fn of(path: &Path) -> Self {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return Self::default();
        };
        let mut tally = Self::default();
        tally.add(path, &metadata);
        if metadata.is_dir() && !is_dataless(&metadata) {
            tally.merge(walk(path));
        }
        tally
    }

    fn add(&mut self, path: &Path, metadata: &fs::Metadata) {
        let allocated = metadata.blocks() * BLOCK;
        self.allocated += allocated;
        self.newest = self.newest.max(metadata.modified().ok());
        if self.secret.is_none() && metadata.is_file() && secrets::is_secret(path) {
            self.secret = Some(path.to_path_buf());
        }
        let cloned = if metadata.is_file() {
            cloned(path)
        } else {
            None
        };
        let Some(cloned) = cloned else {
            self.private += allocated;
            return;
        };
        let private = cloned.private.min(allocated);
        self.private += private;
        let family = self.families.entry(cloned.family).or_insert(Family {
            seen: 0,
            references: cloned.references,
            shared: 0,
        });
        family.seen += 1;
        family.references = family.references.max(cloned.references);
        family.shared = family.shared.max(allocated - private);
    }

    pub(crate) fn merge(&mut self, other: Self) {
        self.allocated += other.allocated;
        self.private += other.private;
        self.newest = self.newest.max(other.newest);
        if self.secret.is_none() {
            self.secret = other.secret;
        }
        for (id, theirs) in other.families {
            match self.families.get_mut(&id) {
                Some(ours) => {
                    ours.seen += theirs.seen;
                    ours.references = ours.references.max(theirs.references);
                    ours.shared = ours.shared.max(theirs.shared);
                }
                None => {
                    self.families.insert(id, theirs);
                }
            }
        }
    }

    /// When anything in the tree was last modified.
    pub(crate) fn newest(&self) -> Option<SystemTime> {
        self.newest
    }

    /// One key or secret found in the tree, if it has any.
    pub(crate) fn secret(&self) -> Option<&Path> {
        self.secret.as_deref()
    }

    pub(crate) fn size(&self) -> Size {
        let mut unique = self.private;
        let mut frees = self.private;
        for family in self.families.values() {
            unique += family.shared;
            if family.seen >= family.references {
                frees += family.shared;
            }
        }
        Size {
            allocated: self.allocated,
            unique,
            frees,
        }
    }
}

/// Measures `path` without following symlinks.
pub(crate) fn measure(path: &Path) -> Size {
    Tally::of(path).size()
}

#[derive(Debug, Default)]
struct Queue {
    folders: Vec<PathBuf>,
    /// Walkers that hold a folder and may still add more.
    busy: usize,
}

/// Counts everything under `root`, not `root` itself, with several threads.
fn walk(root: &Path) -> Tally {
    let queue = Mutex::new(Queue {
        folders: vec![root.to_path_buf()],
        busy: 0,
    });
    let wake = Condvar::new();
    let hard_links: Mutex<HashSet<(u64, u64)>> = Mutex::new(HashSet::new());
    let walkers = thread::available_parallelism().map_or(1, |count| count.get().min(MAX_WALKERS));

    thread::scope(|scope| {
        let workers: Vec<_> = (0..walkers)
            .map(|_| scope.spawn(|| walker(&queue, &wake, &hard_links)))
            .collect();
        let mut total = Tally::default();
        for worker in workers {
            total.merge(worker.join().expect("a walker thread panicked"));
        }
        total
    })
}

fn walker(queue: &Mutex<Queue>, wake: &Condvar, hard_links: &Mutex<HashSet<(u64, u64)>>) -> Tally {
    let mut tally = Tally::default();
    loop {
        let folder = {
            let mut queue = queue.lock().expect("queue lock poisoned");
            loop {
                if let Some(folder) = queue.folders.pop() {
                    queue.busy += 1;
                    break Some(folder);
                }
                if queue.busy == 0 {
                    break None;
                }
                queue = wake.wait(queue).expect("queue lock poisoned");
            }
        };
        let Some(folder) = folder else {
            wake.notify_all();
            return tally;
        };

        let mut found: Vec<PathBuf> = Vec::new();
        for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let path = entry.path();
            if metadata.is_dir() {
                tally.add(&path, &metadata);
                if !is_dataless(&metadata) {
                    found.push(path);
                }

                continue;
            }
            let repeated = metadata.nlink() > 1
                && !hard_links
                    .lock()
                    .expect("hard link lock poisoned")
                    .insert((metadata.dev(), metadata.ino()));
            if !repeated {
                tally.add(&path, &metadata);
            }
        }

        let mut queue = queue.lock().expect("queue lock poisoned");
        queue.folders.append(&mut found);
        queue.busy -= 1;
        drop(queue);
        wake.notify_all();
    }
}

/**
 * APFS gives every clone of a file the same clone id and counts them, and reports the bytes of a
 * file that nothing else references as its private size. A snapshot counts as a reference, so with
 * a Time Machine local snapshot every older file has a private size of 0. The figures are used only
 * for a file the `EF_MAY_SHARE_BLOCKS` flag marks as cloned. The attributes sit in the fork group,
 * read as the extended common group when `FSOPT_ATTR_CMN_EXTENDED` is set. The reply is a length,
 * the set of attributes that came back, then each attribute in bit order, aligned to four bytes
 **/
#[cfg(target_os = "macos")]
fn cloned(path: &Path) -> Option<Cloned> {
    /// Set in the extended flags of a file that is, or was, one side of a clone.
    const EF_MAY_SHARE_BLOCKS: u64 = 0x1;
    /// Missing from the libc crate, from `sys/attr.h`.
    const ATTR_CMNEXT_CLONE_REFCNT: libc::attrgroup_t = 0x1000;

    #[repr(C, packed(4))]
    struct Reply {
        length: u32,
        returned: libc::attribute_set_t,
        private_size: libc::off_t,
        clone_id: u64,
        extended_flags: u64,
        clone_references: u32,
    }

    let wanted = libc::ATTR_CMNEXT_PRIVATESIZE
        | libc::ATTR_CMNEXT_CLONEID
        | libc::ATTR_CMNEXT_EXT_FLAGS
        | ATTR_CMNEXT_CLONE_REFCNT;
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut request = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: wanted,
    };
    let mut reply = MaybeUninit::<Reply>::zeroed();

    // SAFETY: the path is a NUL terminated string, the request and the reply are live for the
    // call, and the size passed is the size of the reply buffer
    let status = unsafe {
        libc::getattrlist(
            c_path.as_ptr(),
            (&raw mut request).cast(),
            reply.as_mut_ptr().cast(),
            size_of::<Reply>(),
            libc::FSOPT_ATTR_CMN_EXTENDED | libc::FSOPT_NOFOLLOW,
        )
    };
    if status != 0 {
        return None;
    }

    // SAFETY: the buffer was zeroed and every field is an integer, so any contents are valid
    let reply = unsafe { reply.assume_init() };
    let returned = reply.returned;
    if returned.forkattr & wanted != wanted || reply.extended_flags & EF_MAY_SHARE_BLOCKS == 0 {
        return None;
    }
    Some(Cloned {
        family: reply.clone_id,
        references: reply.clone_references,
        private: u64::try_from(reply.private_size).ok()?,
    })
}

#[cfg(not(target_os = "macos"))]
fn cloned(_path: &Path) -> Option<Cloned> {
    None
}

/// An evicted iCloud folder holds no blocks, and listing it blocks until macOS downloads it.
#[cfg(target_os = "macos")]
pub(crate) fn is_dataless(metadata: &fs::Metadata) -> bool {
    /// Missing from the libc crate, from `sys/stat.h`.
    const SF_DATALESS: u32 = 0x4000_0000;

    metadata.st_flags() & SF_DATALESS != 0
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn is_dataless(_metadata: &fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use std::process::Command;
    use std::time::Duration;

    use super::*;

    const MEGABYTE: u64 = 1024 * 1024;

    #[test]
    fn human_rounds_to_one_decimal() {
        assert_eq!(Human(0).to_string(), "0B");
        assert_eq!(Human(1023).to_string(), "1023B");
        assert_eq!(Human(1024).to_string(), "1.0K");
        assert_eq!(Human(102_131_302).to_string(), "97.4M");
        assert_eq!(Human(3 * 1024_u64.pow(4)).to_string(), "3.0T");
        assert_eq!(format!("{:>7}", Human(1024)), "   1.0K");
    }

    #[test]
    fn parse_reads_units_and_one_decimal() {
        assert_eq!(parse("42"), Some(42));
        assert_eq!(parse("1K"), Some(1024));
        assert_eq!(
            parse("1.5g"),
            Some(1024_u64.pow(3) + 5 * (1024_u64.pow(3) / 10))
        );
        assert_eq!(parse("big"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn a_tree_is_the_sum_of_its_files() {
        let folder = tempfile::tempdir().unwrap();
        for name in ["a/one", "a/b/two", "three"] {
            let path = folder.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![3_u8; 1024 * 1024]).unwrap();
        }
        let size = measure(folder.path());
        assert!(size.allocated >= 3 * MEGABYTE, "got {size:?}");
        assert!(size.allocated < 4 * MEGABYTE, "got {size:?}");
        assert_eq!(size.frees, size.allocated, "nothing is cloned");
        assert_eq!(size.unique, size.allocated);
    }

    #[test]
    fn newest_is_the_latest_change_anywhere_in_the_tree() {
        let folder = tempfile::tempdir().unwrap();
        let old = folder.path().join("deep/old");
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(&old, b"old").unwrap();
        let future = SystemTime::now() + Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(future)
            .unwrap();

        assert_eq!(Tally::of(folder.path()).newest(), Some(future));
        assert_eq!(Tally::of(&folder.path().join("missing")).newest(), None);
    }

    #[test]
    fn a_key_anywhere_in_the_tree_is_reported() {
        let folder = tempfile::tempdir().unwrap();
        let deep = folder.path().join("a/b");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("notes.txt"), "plain").unwrap();
        assert_eq!(Tally::of(folder.path()).secret(), None);

        fs::write(deep.join("id_ed25519"), "key").unwrap();
        assert_eq!(
            Tally::of(folder.path()).secret(),
            Some(&*deep.join("id_ed25519"))
        );
    }

    #[test]
    fn a_hard_link_counts_once() {
        let folder = tempfile::tempdir().unwrap();
        let original = folder.path().join("original");
        fs::write(&original, vec![1_u8; 1024 * 1024]).unwrap();
        let once = measure(folder.path()).allocated;
        fs::hard_link(&original, folder.path().join("link")).unwrap();
        assert_eq!(measure(folder.path()).allocated, once);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn clones_free_their_blocks_only_when_all_are_removed() {
        let folder = tempfile::tempdir().unwrap();
        let inside = folder.path().join("inside");
        let outside = folder.path().join("outside");
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let original = inside.join("original");
        fs::write(&original, vec![7_u8; 4 * 1024 * 1024]).unwrap();
        let alone = measure(&original);
        assert_eq!(
            alone.frees, alone.allocated,
            "no clone yet, nothing is shared"
        );

        let clone = |to: &Path| {
            let cloned = Command::new("cp")
                .arg("-c")
                .arg(&original)
                .arg(to)
                .status()
                .unwrap();
            assert!(
                cloned.success(),
                "cp -c needs a volume with clones, such as APFS"
            );
        };
        clone(&inside.join("clone"));
        clone(&outside.join("clone"));

        let one = measure(&inside.join("clone"));
        assert_eq!(one.allocated, alone.allocated);
        assert_eq!(one.frees, 0, "the other clones keep every block");

        let two = measure(&inside);
        assert!(
            two.allocated >= 2 * alone.allocated,
            "du counts both, got {two:?}"
        );
        assert!(
            two.unique < 2 * alone.allocated,
            "shared blocks count once, got {two:?}"
        );
        assert!(
            two.frees < alone.allocated,
            "the clone outside keeps the blocks, got {two:?}"
        );
        assert!(two.is_mostly_shared());

        let all = measure(folder.path());
        assert!(all.allocated >= 3 * alone.allocated, "got {all:?}");
        assert!(
            all.frees >= alone.allocated,
            "every clone is inside, got {all:?}"
        );
        assert!(all.frees < 2 * alone.allocated, "got {all:?}");
    }
}
