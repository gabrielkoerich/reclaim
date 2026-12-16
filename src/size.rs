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
#[cfg(target_os = "linux")]
use std::{
    ffi::CString,
    fs::File,
    mem::MaybeUninit,
    os::{fd::AsRawFd as _, unix::ffi::OsStrExt as _, unix::fs::OpenOptionsExt as _},
    sync::{OnceLock, PoisonError},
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

/// Smaller files are not asked for shared extents, the extra open costs more than they share.
#[cfg(target_os = "linux")]
const CLONE_MIN: u64 = 64 * 1024;

/// Extents asked for in one FIEMAP call.
#[cfg(target_os = "linux")]
const EXTENTS: usize = 64;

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
    /// Shared by every clone of one file, until a clone is written to. Unique on its volume.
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
    /// By device and family, as a family is unique only on its volume.
    families: HashMap<(u64, u64), Family>,
    newest: Option<SystemTime>,
    secret: Option<PathBuf>,
    /// Folders on another filesystem than the tree, left out.
    mounts: Vec<PathBuf>,
}

impl Tally {
    /// Measures `path` without following symlinks. An entry that cannot be read counts as zero.
    pub(crate) fn of(path: &Path) -> Self {
        let Ok(metadata) = fs::symlink_metadata(path) else {
            return Self::default();
        };
        let mut tally = Self::default();
        tally.add(path, &metadata);
        if may_enter(&metadata, metadata.dev()) {
            tally.merge(walk(path, metadata.dev()));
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
            cloned(path, metadata)
        } else {
            None
        };
        let Some(cloned) = cloned else {
            self.private += allocated;
            return;
        };
        let private = cloned.private.min(allocated);
        self.private += private;
        let key = (metadata.dev(), cloned.family);
        let family = self.families.entry(key).or_insert(Family {
            seen: 0,
            references: cloned.references,
            shared: 0,
        });
        family.seen += 1;
        family.references = family.references.max(cloned.references);
        family.shared = family.shared.max(allocated - private);
    }

    /// Notes a folder on another filesystem, which the walk does not enter.
    fn leave_out(&mut self, mount: PathBuf) {
        self.mounts.push(mount);
    }

    pub(crate) fn merge(&mut self, other: Self) {
        self.allocated += other.allocated;
        self.private += other.private;
        self.newest = self.newest.max(other.newest);
        if self.secret.is_none() {
            self.secret = other.secret;
        }
        self.mounts.extend(other.mounts);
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

    /// The folders in the tree on another filesystem, which were not walked.
    pub(crate) fn mounts(&self) -> &[PathBuf] {
        &self.mounts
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

/**
 * A walk stays on the filesystem it starts on. A network or FUSE mount in the home folder, such as
 * sshfs, rclone or gvfs, would download every file it lists, as an evicted iCloud folder does
 **/
pub(crate) fn may_enter(metadata: &fs::Metadata, device: u64) -> bool {
    metadata.is_dir() && metadata.dev() == device && !is_dataless(metadata)
}

/// The device of the filesystem that holds `path`, following a symlink.
pub(crate) fn device(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|metadata| metadata.dev())
}

/// Counts everything under `root`, not `root` itself, with several threads. Folders on another
/// device than `device` are listed in the tally, not walked.
fn walk(root: &Path, device: u64) -> Tally {
    let queue = Mutex::new(Queue {
        folders: vec![root.to_path_buf()],
        busy: 0,
    });
    let wake = Condvar::new();
    let hard_links: Mutex<HashSet<(u64, u64)>> = Mutex::new(HashSet::new());
    let walkers = thread::available_parallelism().map_or(1, |count| count.get().min(MAX_WALKERS));

    thread::scope(|scope| {
        let workers: Vec<_> = (0..walkers)
            .map(|_| scope.spawn(|| walker(&queue, &wake, &hard_links, device)))
            .collect();
        let mut total = Tally::default();
        for worker in workers {
            total.merge(worker.join().expect("a walker thread panicked"));
        }
        total
    })
}

fn walker(
    queue: &Mutex<Queue>,
    wake: &Condvar,
    hard_links: &Mutex<HashSet<(u64, u64)>>,
    device: u64,
) -> Tally {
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
            if metadata.is_dir() && metadata.dev() != device {
                tally.leave_out(path);
                continue;
            }

            if metadata.is_dir() {
                tally.add(&path, &metadata);
                if may_enter(&metadata, device) {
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
fn cloned(path: &Path, _metadata: &fs::Metadata) -> Option<Cloned> {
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

/**
 * Linux has no clone id or count, so FIEMAP lists the extents of the file and the ones flagged
 * shared count as the family of the first, which every clone of one file shares. The file system
 * cannot say whether every file that shares an extent is in the tree, so a shared extent never
 * counts in `frees`. A btrfs snapshot shares extents too. ext4 shares none
 **/
#[cfg(target_os = "linux")]
fn cloned(path: &Path, metadata: &fs::Metadata) -> Option<Cloned> {
    if metadata.blocks() * BLOCK < CLONE_MIN || !may_share(path, metadata.dev()) {
        return None;
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let (first, shared) = shared_extents(&file)?;
    let allocated = metadata.blocks() * BLOCK;
    Some(Cloned {
        family: first,
        references: u32::MAX,
        private: allocated.saturating_sub(shared),
    })
}

/// Whether the filesystem of `path` can share extents, asked once per device. ext4, NFS, FUSE and
/// tmpfs cannot, so their files are never opened for FIEMAP.
#[cfg(target_os = "linux")]
fn may_share(path: &Path, device: u64) -> bool {
    /// From `linux/magic.h`: btrfs, XFS, bcachefs and OCFS2.
    const SHARING: [i128; 4] = [0x9123_683E, 0x5846_5342, 0xCA45_1A4E, 0x7461_636F];
    static KNOWN: OnceLock<Mutex<HashMap<u64, bool>>> = OnceLock::new();

    let known = KNOWN.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(shares) = known
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&device)
    {
        return *shares;
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut volume = MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: the path is NUL terminated and `volume` is a live buffer of the right type
    let status = unsafe { libc::statfs(c_path.as_ptr(), volume.as_mut_ptr()) };
    if status != 0 {
        return false;
    }
    // SAFETY: statfs returned 0, so it filled the buffer
    let volume = unsafe { volume.assume_init() };
    let shares = SHARING.contains(&i128::from(volume.f_type));
    known
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(device, shares);
    shares
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn cloned(_path: &Path, _metadata: &fs::Metadata) -> Option<Cloned> {
    None
}

/// One extent in the reply of `FS_IOC_FIEMAP`, a `struct fiemap_extent` of `linux/fiemap.h`.
#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Extent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

/// A `struct fiemap` with room for [`EXTENTS`] extents.
#[cfg(target_os = "linux")]
#[repr(C)]
struct Fiemap {
    start: u64,
    length: u64,
    flags: u32,
    mapped_extents: u32,
    extent_count: u32,
    reserved: u32,
    extents: [Extent; EXTENTS],
}

/// The physical start of the first shared extent of the file and the bytes of all shared ones,
/// or `None` when nothing is shared or the file system has no FIEMAP.
#[cfg(target_os = "linux")]
fn shared_extents(file: &File) -> Option<(u64, u64)> {
    /// `_IOWR('f', 11, struct fiemap)` from `linux/fs.h`, signed where musl takes an int. Arches with
    /// 13 size bits put read and write as 6 at bit 29, which is the same 0xC000_0000.
    #[cfg(target_env = "musl")]
    const FS_IOC_FIEMAP: libc::Ioctl = 0xC020_660B_u32.cast_signed();
    #[cfg(not(target_env = "musl"))]
    const FS_IOC_FIEMAP: libc::Ioctl = 0xC020_660B;
    const FIEMAP_EXTENT_LAST: u32 = 0x1;
    const FIEMAP_EXTENT_SHARED: u32 = 0x2000;

    let mut first: Option<u64> = None;
    let mut bytes: u64 = 0;
    let mut start: u64 = 0;
    loop {
        let mut request = Fiemap {
            start,
            length: u64::MAX - start,
            flags: 0,
            mapped_extents: 0,
            extent_count: u32::try_from(EXTENTS).ok()?,
            reserved: 0,
            extents: [Extent::default(); EXTENTS],
        };
        // SAFETY: the descriptor is open for the call, and the request is a live `struct fiemap`
        // with room for the `extent_count` extents it asks for
        let status = unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP, &raw mut request) };
        if status != 0 {
            return None;
        }
        let mapped = usize::try_from(request.mapped_extents).ok()?.min(EXTENTS);
        let extents = request.extents.get(..mapped)?;
        for extent in extents {
            if extent.flags & FIEMAP_EXTENT_SHARED != 0 {
                first.get_or_insert(extent.physical);
                bytes = bytes.saturating_add(extent.length);
            }
        }
        match extents.last() {
            Some(last) if last.flags & FIEMAP_EXTENT_LAST == 0 => {
                let next = last.logical.saturating_add(last.length);
                // A reply that does not move forward would ask the same again forever
                if next <= start {
                    break;
                }
                start = next;
            }
            Some(_) | None => break,
        }
    }
    first.map(|first| (first, bytes))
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
    use std::{
        env,
        process::{Command, Stdio},
        time::Duration,
    };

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

    #[test]
    fn a_folder_on_another_filesystem_is_listed_not_walked() {
        let folder = tempfile::tempdir().unwrap();
        fs::write(folder.path().join("top"), vec![1_u8; 1024 * 1024]).unwrap();
        let mount = folder.path().join("mount");
        fs::create_dir_all(mount.join("deep")).unwrap();
        fs::write(mount.join("deep/file"), vec![2_u8; 4 * 1024 * 1024]).unwrap();
        let device = device(folder.path()).unwrap();

        let same = walk(folder.path(), device);
        assert!(same.mounts().is_empty(), "{:?}", same.mounts());
        assert!(same.size().allocated >= 5 * MEGABYTE, "{:?}", same.size());

        // Walked as if it started on another device, every folder in it is a mount
        let other = walk(folder.path(), device.wrapping_add(1));
        assert_eq!(other.mounts(), [mount]);
        assert!(other.size().allocated < 2 * MEGABYTE, "{:?}", other.size());
    }

    /// CI mounts a tmpfs at `RECLAIM_TEST_MOUNT`, inside a folder of the test volume.
    #[test]
    fn a_real_mount_inside_the_tree_is_not_walked() {
        let Some(mount) = env::var_os("RECLAIM_TEST_MOUNT").map(PathBuf::from) else {
            return;
        };
        let outside = mount.parent().unwrap();
        assert_ne!(
            device(&mount),
            device(outside),
            "{} is no mount",
            mount.display()
        );
        fs::write(mount.join("big"), vec![3_u8; 4 * 1024 * 1024]).unwrap();

        let tally = Tally::of(outside);
        assert_eq!(tally.mounts(), [mount.as_path()]);
        assert!(tally.size().allocated < 4 * MEGABYTE, "{:?}", tally.size());
        assert!(
            measure(&mount).allocated >= 4 * MEGABYTE,
            "named, it is walked"
        );
    }

    /// Clones `original` to `to`, or returns false when the volume cannot. `RECLAIM_EXPECT_CLONE=1`
    /// makes a volume that cannot an error, so a broken probe never skips the test in CI.
    fn clone_file(original: &Path, to: &Path) -> bool {
        let mut command = Command::new("cp");
        if cfg!(target_os = "macos") {
            command.arg("-c");
        } else {
            command.arg("--reflink=always");
        }
        let cloned = command
            .arg(original)
            .arg(to)
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        let expected =
            cfg!(target_os = "macos") || env::var("RECLAIM_EXPECT_CLONE").as_deref() == Ok("1");
        assert!(
            cloned || !expected,
            "cp could not clone in {}, the volume must clone",
            original.display()
        );
        cloned
    }

    #[test]
    fn clones_free_their_blocks_only_when_all_are_removed() {
        let folder = tempfile::tempdir().unwrap();
        let inside = folder.path().join("inside");
        let outside = folder.path().join("outside");
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let original = inside.join("original");
        fs::write(&original, vec![7_u8; 4 * 1024 * 1024]).unwrap();
        // Written out, so the extents are on disk before FIEMAP reads them
        fs::File::open(&original).unwrap().sync_all().unwrap();
        let alone = measure(&original);
        assert_eq!(
            alone.frees, alone.allocated,
            "no clone yet, nothing is shared"
        );

        if !clone_file(&original, &inside.join("clone")) {
            return;
        }
        assert!(clone_file(&original, &outside.join("clone")));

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
        if cfg!(target_os = "macos") {
            assert!(
                all.frees >= alone.allocated,
                "every clone is inside, got {all:?}"
            );
            assert!(all.frees < 2 * alone.allocated, "got {all:?}");
        } else {
            // Linux cannot count the files that share an extent, so shared blocks never free
            assert!(all.frees < alone.allocated, "got {all:?}");
            assert!(all.unique < 2 * alone.allocated, "got {all:?}");
        }
    }
}
