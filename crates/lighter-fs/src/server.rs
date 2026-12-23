//! The passthrough filesystem.
//!
//! One request in, one reply out, with no state beyond the inode and handle
//! registry. Every operation is a small translation followed by a macOS
//! syscall, and the translations are where all the interesting bugs live —
//! errno tables, open flags, seek constants and uid mapping each differ between
//! the two systems in ways that are invisible until something behaves
//! plausibly and wrongly.
//!
//! # Coherence
//!
//! The cache policy selects name and attribute leases, shortened to zero for
//! recently changed host directories. With the guest notification extension,
//! ordinary host changes invalidate individual entries and lost event detail
//! invalidates the entire share. Leases still expire independently of event
//! delivery. Without a working watcher, caching is disabled. Guest writes
//! reach the host when the guest page cache is flushed.
//!
//! # Identity
//!
//! A container runs as root and expects to own the files it can see. The host
//! process is one ordinary user. The map is therefore one pair in each
//! direction — host user to guest root, and back — and everything else passes
//! through unchanged so that a genuinely foreign uid still looks foreign.

use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use crate::cache::{Answer, Invalidator, Policy, Timings};
use crate::errno::linux;
use crate::fsevents::Watcher;
use crate::fuse::{self, Attr, EntryOut, InHeader, get_name, get_u32, get_u64, op};
use crate::inode::{Inode, Located, OpenDir, OpenFile, Reference, Registry};
use crate::opencache::OpenCache;
use crate::stats::Stats;
use crate::sys::{
    self, LINUX_O_APPEND, LINUX_O_CREAT, LINUX_O_DIRECTORY, LINUX_O_EXCL, LINUX_O_NOFOLLOW,
    TimeSpec,
};

/// The largest write we accept in one request, and the readahead we permit.
///
/// 256 KiB is 64 pages, which is what `max_pages` below advertises. Larger
/// values are legal and faster, but every one of them has to fit in a single
/// descriptor chain, and our virtqueues hold 256 descriptors.
pub const MAX_WRITE: u32 = 256 * 1024;
const MAX_PAGES: u16 = (MAX_WRITE / 4096) as u16;

/// A guest name may not exceed this. Matches Linux's `NAME_MAX`.
const NAME_MAX: usize = 255;

/// Where a reply is written.
///
/// The server does not know whether it is filling a virtqueue descriptor chain
/// or a test's `Vec`, which is what lets the whole protocol be tested without a
/// VM.
pub trait Sink {
    /// How many bytes may still be written, header included.
    fn capacity(&self) -> usize;
    /// Appends. Fails rather than truncating if it would exceed
    /// [`Sink::capacity`], because a short reply is read by the guest as a
    /// well-formed reply about something else.
    fn write(&mut self, data: &[u8]) -> Result<(), SinkFull>;
    /// Appends up to `len` bytes of `fd` from `offset`, read straight into
    /// wherever the sink's bytes live, and says how many arrived. A READ
    /// reply is most of the bytes the guest ever receives, and this is what
    /// lets it cross from the file to the guest's pages in one copy.
    fn fill(&mut self, fd: RawFd, offset: u64, len: usize) -> Result<usize, FillError>;
    /// Overwrites the first `head.len()` bytes already written. A reply's
    /// length is in its header, and a filled reply's length is only known
    /// once the body is in place.
    fn rewrite_head(&mut self, head: &[u8]) -> Result<(), SinkFull>;
}

/// The reply did not fit the buffers the guest supplied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SinkFull;

/// Why a [`Sink::fill`] delivered nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillError {
    /// More was asked for than the sink can hold.
    Full,
    /// The read itself failed, with the Linux errno the guest should see.
    Read(i32),
}

impl Sink for Vec<u8> {
    fn capacity(&self) -> usize {
        usize::MAX
    }

    fn write(&mut self, data: &[u8]) -> Result<(), SinkFull> {
        self.extend_from_slice(data);
        Ok(())
    }

    fn fill(&mut self, fd: RawFd, offset: u64, len: usize) -> Result<usize, FillError> {
        let start = self.len();
        self.resize(start + len, 0);
        match sys::read_at(fd, &mut self[start..], offset) {
            Ok(read) => {
                self.truncate(start + read);
                Ok(read)
            }
            Err(errno) => {
                self.truncate(start);
                Err(FillError::Read(errno))
            }
        }
    }

    fn rewrite_head(&mut self, head: &[u8]) -> Result<(), SinkFull> {
        let slot = self.get_mut(..head.len()).ok_or(SinkFull)?;
        slot.copy_from_slice(head);
        Ok(())
    }
}

/// What a handled request answers with.
enum Reply {
    Bytes(Vec<u8>),
    /// Up to `len` bytes of an open file, to be read into the reply itself.
    File {
        file: Arc<OpenFile>,
        offset: u64,
        len: usize,
    },
}

/// Why held-back creates were queued, by trigger: diagnostics, under
/// `LIGHTER_FS_STATS`, for the question "who is making pnpm's files early".
const MATERIALIZE_WHY: [&str; 10] = [
    "settle-file",
    "settle-dir",
    "all",
    "write",
    "setattr",
    "rename",
    "link",
    "release",
    "fsync",
    "other",
];
static MATERIALIZE_N: [std::sync::atomic::AtomicU64; 10] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// A stat of nothing, typed like `inode`: what a bound inode answers with
/// when it cannot be stat'd at all (its create failed), so the kind at
/// least is right and the guest sees an empty file rather than EIO.
fn libc_stat_default(inode: &Inode) -> libc::stat {
    // SAFETY: `libc::stat` is plain data; all-zero is a valid value.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    st.st_mode = if inode.is_dir {
        libc::S_IFDIR | 0o755
    } else if inode.is_symlink {
        libc::S_IFLNK | 0o777
    } else {
        libc::S_IFREG | 0o644
    };
    st.st_nlink = 1;
    st
}

/// A create acknowledged and not yet queued, with everything the guest has
/// promised about it since: the name it will be made under (a rename of a
/// held file just moves this), the bytes written into it, the flags and
/// mode of the open. See [`Server::materialize_why`].
///
/// pnpm writes every store file under a temporary name, closes it and
/// renames it into place — a create, a write and a rename queued for each
/// of fifty thousand files an install. Held, the three become one job that
/// creates the final name and writes the bytes into it.
struct Held {
    parent: std::sync::Arc<Inode>,
    name: CString,
    flags: u32,
    mode: u32,
    writes: Vec<(u64, Vec<u8>)>,
    bytes: usize,
    since: std::time::Instant,
    /// Where the file's bits are kept once it exists, if they need to be:
    /// on a network share, or bits the host file cannot have ([`lifted`]).
    keep: Arc<Modes>,
    network: bool,
}

/// Bytes one held file may accumulate before its create is queued, and all
/// held files together. Small on purpose: a held file is one the Mac cannot
/// see yet.
const HELD_FILE_CAP: usize = 4 << 20;
const HELD_TOTAL_CAP: usize = 64 << 20;

/// How long a create may stay held with nothing forcing it. pnpm writes,
/// closes and renames a store file within a millisecond; a file a container
/// wrote and forgot about is on the Mac within this.
const HOLD_GRACE: std::time::Duration = std::time::Duration::from_millis(50);

/// Files up to this size are copied rather than cloned; see `clone_over`.
/// `LIGHTER_FS_COPY_MAX` overrides it (0 clones everything).
fn copy_instead_of_clone_max() -> u64 {
    std::env::var("LIGHTER_FS_COPY_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(256 << 10)
}

/// How many creates may be held at once. Past this the oldest are queued,
/// and queuing is where the window's backpressure lives: a held create
/// occupies no slot, so without a cap a `cp -a` of sixty thousand files
/// returned in three seconds with six seconds of creates still to come —
/// paid by whatever ran next, and a visibility window of seconds rather
/// than milliseconds. pnpm holds each store file for about a millisecond
/// across four threads; a few hundred is room to spare.
const HELD_MAX: usize = 256;

#[derive(Default)]
struct Holding {
    map: std::sync::Mutex<std::collections::HashMap<u64, Held>>,
    /// Held nodeids, oldest first: what the cap and the settler walk.
    order: std::sync::Mutex<std::collections::VecDeque<u64>>,
    bytes: AtomicUsize,
    /// Signalled when a create is held (and at stop): the settler parks on
    /// it while nothing is held. It polled every 25 ms instead, and two
    /// shares' settlers were 80 wakeups a second on a machine doing
    /// nothing — more than half of what the Mac counted against it.
    wake: std::sync::Condvar,
}

/// Writes all of `data` at `offset`.
fn write_fully(fd: std::os::fd::RawFd, data: &[u8], offset: u64) -> Result<(), i32> {
    let mut at = 0usize;
    while at < data.len() {
        match sys::write_at(fd, &data[at..], offset + at as u64) {
            Ok(0) => return Err(linux::EIO),
            Ok(n) => at += n,
            Err(errno) => return Err(errno),
        }
    }
    Ok(())
}

/// The job a held create becomes: the open, the attributes promised
/// meanwhile, the bytes written meanwhile, and the binding.
fn create_job(
    registry: std::sync::Arc<Registry>,
    open_cache: Arc<OpenCache>,
    park_creates: bool,
    nodeid: u64,
    inode: std::sync::Arc<Inode>,
    held: Held,
) -> crate::apply::Job {
    let Held {
        parent,
        name,
        flags,
        mode,
        writes,
        keep,
        network,
        ..
    } = held;
    let keys = crate::apply::Keys::of(&[parent.id(), nodeid]);
    let job = move || {
        if inode.is_cancelled() {
            // Replaced before it existed; nothing to make.
            inode.bind_failed(linux::ENOENT);
            registry.release_if_unwanted(inode.id());
            for _ in &writes {
                inode.write_applied(Err(linux::ENOENT));
            }
            parent.remove_pending_child(name.to_bytes(), nodeid);
            registry.release_if_unwanted(parent.id());
            return;
        }
        // A write-only open is made read-write on the host: the guest's
        // own access check has passed, the creating open ignores the mode
        // it sets, and the cached descriptor then serves the read a clone
        // or a copy of this file will make of it — pnpm imports every store
        // file it has just written, and a write-only descriptor cannot be
        // read from or cloned from.
        // Not append-mode either: the guest kernel supplies an append's
        // offset, and the cached descriptor serves every writer of the file.
        let flags = flags & !0o2000;
        let host_flags = if flags & 0o3 == 1 {
            (flags & !0o3) | 2
        } else {
            flags
        };
        let create = || {
            let fd = parent.under_name(&name, |dir, at| {
                sys::openat_path(
                    dir,
                    at,
                    host_flags | LINUX_O_CREAT | LINUX_O_EXCL | LINUX_O_NOFOLLOW,
                    servable(mode, false),
                )
            })?;
            let st = sys::stat_fd(fd.as_raw_fd())?;
            Ok((fd, st))
        };
        let mut result = create();
        // The guest was told this file exists, so an open refused for want
        // of room is not the end of it: the job lets go of what the shortage
        // asks, as a request would, and makes the file again. Nothing was
        // made by the refused open (the table, or the server, refused it
        // before the name was), so the second try cannot find a file of its
        // own in the way.
        if let Err(errno) = result
            && let Some(shortage) =
                crate::inode::Shortage::of(errno, inode.remote().map(|remote| remote.dev()))
        {
            registry.pool().relieve(shortage, errno);
            result = create();
        }
        match result {
            Ok((fd, mut st)) => {
                // The bytes promised while the create was held back are the
                // create's to keep — and then the attributes, since a write
                // moves the time and the last promise made wins. Counted as
                // applied only once the file is bound: until then a lookup
                // answers from the promise, whose size is what was written,
                // and counted at once that size went back to zero while the
                // file was still a promise. A lookup in that window was told
                // the file was empty, and the guest read nothing from it:
                // every few runs on an SMB share, where the window is a round
                // trip or three, for a file written and renamed over another
                // (#69).
                let written: Vec<_> = writes
                    .iter()
                    .map(|(offset, data)| write_fully(fd.as_raw_fd(), data, *offset))
                    .collect();
                let kept = inode.pending_meta().map_or(mode, |meta| meta.mode);
                if network || lifted(kept, false) {
                    keep.keep(&inode, Some(&parent), fd.as_raw_fd(), kept & 0o7777);
                }
                if let Some(meta) = inode.pending_meta() {
                    if meta.mode & 0o7777 != mode & 0o7777 {
                        let _ = sys::chmod_fd(fd.as_raw_fd(), servable(meta.mode & 0o7777, false));
                    }
                    if meta.atime != meta.born || meta.mtime != meta.born {
                        let _ = sys::utimes_fd(
                            fd.as_raw_fd(),
                            TimeSpec::At(meta.atime.0, meta.atime.1 as u32),
                            TimeSpec::At(meta.mtime.0, meta.mtime.1 as u32),
                        );
                        // APFS moves a file's birth time back to a modification
                        // time set earlier than it — and the promised time is
                        // earlier, the guest having been answered before the
                        // host made the file. The identity a parked file is
                        // checked by later must be the one that resulted.
                        if let Ok(again) = sys::stat_fd(fd.as_raw_fd()) {
                            st = again;
                        }
                    }
                }
                // The open file goes in the open cache, which is what lets the
                // guest keep reading and writing after an unlink, as a real
                // file handle would. A file holds no metadata reference of
                // its own (`Inode::may_hold`), so it is bound parked; so is a
                // directory at a full share, or on a network volume without
                // room, where the reference would be parked the instant it
                // was bound.
                let remote = inode.remote().cloned();
                let meta = if !inode.is_dir
                    || (park_creates && registry.at_budget())
                    || remote.as_ref().is_some_and(|remote| !remote.room())
                {
                    None
                } else {
                    sys::dup(&fd).ok()
                };
                // Cache first, bind second: a reader that settles the instant
                // `pending` clears must find the descriptor already there, or
                // it reopens by path — which an unlinked file no longer has.
                open_cache.put_file(
                    nodeid,
                    std::sync::Arc::new(OpenFile {
                        fd,
                        readable: true,
                        writable: flags & 0o3 != 0,
                    }),
                    remote,
                );
                match meta {
                    Some(meta) => registry.bind_pending(
                        nodeid,
                        &inode,
                        meta,
                        st.st_dev as i64,
                        st.st_ino,
                        birth(&st),
                    ),
                    None => registry.bind_pending_parked(
                        nodeid,
                        &inode,
                        st.st_dev as i64,
                        st.st_ino,
                        (st.st_birthtime, st.st_birthtime_nsec),
                    ),
                }
                for result in written {
                    inode.write_applied(result);
                }
            }
            Err(errno) => {
                // Who holds the name on the host, and whether it is one of
                // ours: the race this reports is between two of the guest's
                // own writers, and the loser's identity says which path let
                // it through.
                let holder = parent
                    .reference()
                    .ok()
                    .and_then(|r| sys::stat_at(r.raw_fd(), &name).ok())
                    .map(|st| {
                        let known = registry.identified(st.st_dev as i64, st.st_ino, birth(&st));
                        format!(
                            "ino={} size={} nodeid={:?} pending={:?}",
                            st.st_ino,
                            st.st_size,
                            known.as_ref().map(|i| i.id()),
                            known.as_ref().map(|i| i.is_pending())
                        )
                    });
                tracing::warn!(
                    errno,
                    name = %name.to_string_lossy(),
                    nodeid,
                    holder,
                    gone = parent.name_pending_gone(name.to_bytes()),
                    promised = ?parent.pending_child(name.to_bytes()),
                    "an acknowledged create failed to apply"
                );
                inode.bind_failed(errno);
                registry.release_if_unwanted(inode.id());
                for _ in &writes {
                    inode.write_applied(Err(errno));
                }
            }
        }
        // Settled either way: the host directory answers for this name now
        // — with the file, or honestly without it.
        parent.remove_pending_child(name.to_bytes(), nodeid);
        registry.release_if_unwanted(parent.id());
    };
    crate::apply::Job::of(crate::apply::Kind::Create, keys, 0, job)
}

/// Queues the held create for `nodeid`, if it is still held.
fn materialize_held(
    holding: &Holding,
    apply: &crate::apply::Apply,
    registry: &std::sync::Arc<Registry>,
    open_cache: &Arc<OpenCache>,
    park_creates: bool,
    nodeid: u64,
) -> bool {
    // Taken from the map and queued under the map's lock. Let go of between
    // the two, a rename that found the create gone took it for queued and
    // was queued first: its job ran before the create, and failed ENOENT
    // ("an acknowledged rename failed to apply"), and the create then made
    // the file under the name the guest had renamed away. Postgres's
    // `pg_internal.init`, on an SMB share, where the gap is long enough to
    // land in (#69). Nothing the queue runs takes this lock.
    let mut map = holding.map.lock().expect("held creates poisoned");
    let Some(held) = map.remove(&nodeid) else {
        return false;
    };
    holding.bytes.fetch_sub(held.bytes, Ordering::Relaxed);
    let parent = held.parent.clone();
    let inode = registry.get(nodeid);
    let Some(inode) = inode else {
        drop(map);
        // Forgotten before it was made: nothing to make.
        parent.remove_pending_child(held.name.to_bytes(), nodeid);
        registry.release_if_unwanted(parent.id());
        return true;
    };
    let seq = apply.push(create_job(
        registry.clone(),
        open_cache.clone(),
        park_creates,
        nodeid,
        inode.clone(),
        held,
    ));
    drop(map);
    parent.settled_by(seq);
    inode.settled_by(seq);
    true
}

/// Queues every held create older than the grace period.
fn materialize_stale(
    holding: &Holding,
    apply: &crate::apply::Apply,
    registry: &std::sync::Arc<Registry>,
    open_cache: &Arc<OpenCache>,
    park_creates: bool,
) {
    loop {
        let oldest = {
            let map = holding.map.lock().expect("held creates poisoned");
            let mut order = holding.order.lock().expect("held order poisoned");
            // Entries already queued or withdrawn have left the map; they
            // are dropped from the front as they are met.
            while let Some(&front) = order.front()
                && !map.contains_key(&front)
            {
                order.pop_front();
            }
            match order.front() {
                Some(&front) if map[&front].since.elapsed() > HOLD_GRACE => {
                    order.pop_front();
                    Some(front)
                }
                _ => None,
            }
        };
        let Some(nodeid) = oldest else {
            break;
        };
        materialize_held(holding, apply, registry, open_cache, park_creates, nodeid);
    }
}

/// What the Rosetta share answers, and for which file. See [`Server::serve_rosetta`].
struct Rosetta {
    dev: i64,
    ino: u64,
    key: Vec<u8>,
}

/// A shared directory.
/// A share's descriptors, as the pool sees them: the inodes it remembers
/// and the files it holds open for the guest.
struct Hold {
    registry: Arc<Registry>,
    open_cache: Arc<OpenCache>,
    volfs: Arc<Volfs>,
    volumes: Arc<Volumes>,
}

/// Which volumes serve `/.vol/<dev>/<ino>`, by device.
///
/// A share spans every volume mounted inside it, and only some serve
/// identity paths: APFS and HFS+ do, while exFAT, FAT and SMB do not. Probed
/// once for the share's root, a drive or a NAS mounted under `/Volumes` was
/// handed identity paths that did not exist, and every extended attribute on
/// it failed with ENOENT (#53).
#[derive(Default)]
struct Volfs(std::sync::RwLock<std::collections::HashMap<i64, bool>>);

impl Volfs {
    /// A path that names what `fd` is open on: by identity where its volume
    /// allows, since F_GETPATH answers from the vnode name cache, which for a
    /// file created under a temporary name and renamed into place can still
    /// be the temporary name (pnpm does that to every store file, and the
    /// resulting ENOENT killed one install in three).
    fn path_of(&self, fd: RawFd) -> Result<PathBuf, i32> {
        let st = sys::stat_fd(fd)?;
        let dev = st.st_dev as i64;
        match self.identity(fd, dev, st.st_ino) {
            Some(identity) => Ok(identity),
            None => sys::path_of(fd),
        }
    }

    /// `/.vol/<dev>/<ino>`, if the volume `fd` is open on serves identity
    /// paths.
    fn identity(&self, fd: RawFd, dev: i64, ino: u64) -> Option<PathBuf> {
        let known = self.0.read().expect("volfs poisoned").get(&dev).copied();
        let serves = known.unwrap_or_else(|| {
            let serves = Volfs::probe(fd);
            self.0.write().expect("volfs poisoned").insert(dev, serves);
            serves
        });
        serves.then(|| PathBuf::from(format!("/.vol/{dev}/{ino}")))
    }

    /// Asked of the volume's root, which is always there: the file at hand
    /// may already be unlinked, and would answer no for a volume that serves.
    fn probe(fd: RawFd) -> bool {
        // SAFETY: fstatfs fills the zeroed struct for an open descriptor.
        let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatfs(fd, &mut fs) } != 0 {
            return false;
        }
        // SAFETY: f_mntonname is NUL-terminated by the kernel.
        let root = unsafe { std::ffi::CStr::from_ptr(fs.f_mntonname.as_ptr()) };
        let root = Path::new(std::ffi::OsStr::from_bytes(root.to_bytes()));
        std::fs::symlink_metadata(root).is_ok_and(|st| {
            use std::os::unix::fs::MetadataExt;
            std::fs::symlink_metadata(format!("/.vol/{}/{}", st.dev(), st.ino())).is_ok()
        })
    }

    /// Forgets a volume: macOS gives the next one mounted the same number.
    fn forget(&self, dev: i64) {
        self.0.write().expect("volfs poisoned").remove(&dev);
    }
}

/// What the share's volumes are, by device, learned once each.
#[derive(Default)]
struct Volumes(std::sync::RwLock<std::collections::HashMap<i64, Volume>>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Volume {
    /// On this Mac: a request is served on the vCPU that asked for it only
    /// when its volume is known to be (see [`Server::may_block`]). A request
    /// on a network volume (SMB, NFS, AFP, WebDAV) waits for the server at
    /// the other end, and served on a vCPU it stopped that CPU for as long: a
    /// NAS that hung for 48 seconds froze three of the guest's CPUs, one for
    /// 40, and the guest logged RCU stalls. On a worker, the same hang stalls
    /// only the requests that touch that volume.
    local: bool,
    /// Keeps permission bits. On a volume that does not (exFAT, FAT) a
    /// container's chmod is kept in its ownership record (issue #69).
    permissions: bool,
}

impl Volumes {
    fn known(&self, dev: i64) -> Option<Volume> {
        self.0.read().expect("volumes poisoned").get(&dev).copied()
    }

    /// Whether `dev` keeps permission bits; a volume not yet learned is
    /// taken to, as every volume once was.
    fn keeps_permissions(&self, dev: i64) -> bool {
        self.known(dev).is_none_or(|volume| volume.permissions)
    }

    /// Whether `dev` is known to be a network share, whose permissions its
    /// server decides ([`Modes`]).
    fn network(&self, dev: i64) -> bool {
        self.known(dev).is_some_and(|volume| !volume.local)
    }

    /// Learns from `fd`'s volume. Never on a vCPU: asked of a hung network
    /// volume, `fstatfs` waits for it too, which is what a vCPU must not do.
    /// The registry is told whether files there need their birth times to be
    /// told apart ([`Registry::identified`]).
    fn learn(&self, dev: i64, fd: RawFd, registry: &Registry) {
        // SAFETY: fstatfs fills the zeroed struct for an open descriptor.
        let mut fs: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatfs(fd, &mut fs) } == 0 {
            let volume = Volume {
                local: fs.f_flags & libc::MNT_LOCAL as u32 != 0,
                permissions: sys::keeps_permissions(fd).unwrap_or(true),
            };
            registry.identify_by_birth(dev, !volume.local);
            registry.remote_volume(dev, !volume.local);
            self.0
                .write()
                .expect("volumes poisoned")
                .insert(dev, volume);
        }
    }

    /// Forgets a volume: macOS gives the next one mounted the same number.
    fn forget(&self, dev: i64) {
        self.0.write().expect("volumes poisoned").remove(&dev);
    }
}

/// Whether a request may be served again after a network volume's server
/// refused it an open: those that only read, whose first attempt changed
/// nothing.
fn retries_on_refusal(opcode: u32) -> bool {
    matches!(
        opcode,
        op::LOOKUP
            | op::GETATTR
            | op::STATX
            | op::READLINK
            | op::READ
            | op::STATFS
            | op::GETXATTR
            | op::LISTXATTR
            | op::ACCESS
            | op::READDIR
            | op::READDIRPLUS
            | op::LSEEK
    )
}

/// Whether a chmod failed because the server would not take it, rather than
/// because the file is not there to change.
fn refused(errno: i32) -> bool {
    errno == linux::EACCES || errno == linux::EPERM || errno == linux::EOPNOTSUPP
}

/// The permission bits containers set on a network share, kept in each
/// file's ownership record ([`crate::ownership`]) as well as tried on the
/// file itself (#69).
///
/// A share's server decides permissions for itself. A QNAP's Samba, with
/// inherited ACLs, refuses every client's chmod, its owner's included, and
/// gives every new file `rwxrwxr-x`; another accepts a chmod and changes
/// nothing, and the Mac's SMB client reports the bits it asked for until its
/// cache lapses, so a check after the fact is fooled for seconds. A database
/// that made its directory `0700` would find it `0755` on its next start.
/// So the bits a container sets are recorded, from the request or from the
/// apply queue's job, and read back in place of the file's: a server that
/// takes the chmod shows them to the Mac and the network too, and one that
/// does not still cannot change what containers see. This is where Docker
/// Desktop keeps them, in its format.
struct Modes {
    root: PathBuf,
    /// [`Server::ownership`], which the first record turns on.
    ownership: Arc<AtomicBool>,
    registry: Arc<Registry>,
    /// A share that cannot hold extended attributes cannot keep anything;
    /// said once, not once per file.
    warned: AtomicBool,
}

impl Modes {
    /// Records `mode` as the bits of the file `fd` holds open, keeping the
    /// owner it has recorded, if any. On failure the file shows the server's
    /// bits, as it did before, and the failure is said once.
    fn keep(&self, inode: &Inode, parent: Option<&Inode>, fd: RawFd, mode: u32) {
        if let Err(errno) = self.try_keep(inode, parent, fd, mode, None)
            && !self.warned.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                errno,
                "a container's permissions could not be kept on a network share; containers see the server's own there"
            );
        }
    }

    /// Records `mode` as the bits of a special file just made in the
    /// regular file standing in for it, and what it is.
    fn keep_special(
        &self,
        inode: &Inode,
        parent: &Inode,
        fd: RawFd,
        mode: u32,
        special: crate::ownership::Special,
    ) -> Result<(), i32> {
        self.try_keep(inode, Some(parent), fd, mode, Some(special))
    }

    /// `special` says what the file is; `None` keeps what the record says.
    fn try_keep(
        &self,
        inode: &Inode,
        parent: Option<&Inode>,
        fd: RawFd,
        mode: u32,
        special: Option<crate::ownership::Special>,
    ) -> Result<(), i32> {
        use crate::ownership::{MARKER, Mark, Owner, RECORD, encode, parse};
        let ((uid, gid), recorded) = match inode.owner() {
            Owner::Set {
                uid, gid, special, ..
            } => ((uid, gid), special),
            Owner::Mac => ((0, 0), None),
            Owner::Unknown => {
                let mut record = [0u8; 128];
                match sys::get_xattr_fd(fd, RECORD, &mut record) {
                    Ok(len) => parse(&record[..len]).map_or(((0, 0), None), |owner| {
                        (owner.recorded().unwrap_or((0, 0)), owner.special())
                    }),
                    Err(errno) if errno == linux::ENODATA || errno == linux::ERANGE => {
                        ((0, 0), None)
                    }
                    Err(errno) => return Err(errno),
                }
            }
        };
        let special = special.or(recorded);
        self.mark_root();
        let place = if parent.is_none() {
            inode.place()
        } else {
            None
        };
        if let Some(parent) = parent.or(place.as_ref().map(|(parent, _)| &**parent))
            && parent.mark() != Mark::Marked
        {
            // Before the record, as [`Server::record_owner`] marks it.
            let dir = parent.reference()?;
            with_owner_write_fd(dir.raw_fd(), || {
                sys::set_xattr_fd(dir.raw_fd(), MARKER, b"1")
            })?;
            parent.set_mark(Mark::Marked);
        }
        let record = encode(uid, gid, mode, true, special);
        with_owner_write_fd(fd, || {
            set_ours(
                || sys::set_xattr_fd(fd, RECORD, &record),
                || sys::remove_xattr_fd(fd, RECORD),
            )
        })?;
        inode.set_owner(Owner::Set {
            uid,
            gid,
            mode: Some(mode & 0o7777),
            kept: true,
            special,
        });
        Ok(())
    }

    /// From the first record on, this share reads them, now and after a
    /// restart: the marker on its root is what a new server looks for.
    fn mark_root(&self) {
        if self.ownership.swap(true, Ordering::SeqCst) {
            return;
        }
        let marked = std::ffi::CString::new(self.root.as_os_str().as_encoded_bytes())
            .map_err(|_| linux::EINVAL)
            .and_then(|root| sys::set_xattr(&root, crate::ownership::MARKER, b"1", 0));
        match marked {
            Ok(()) => {
                if let Some(root) = self.registry.get(1) {
                    root.set_mark(crate::ownership::Mark::Marked);
                }
            }
            Err(errno) => tracing::warn!(
                root = %self.root.display(),
                errno,
                "could not mark the share as recording owners; they will be read again only after the next chown"
            ),
        }
    }
}

impl crate::inode::Release for Hold {
    fn release_device(&self, dev: i64) -> usize {
        self.volfs.forget(dev);
        self.volumes.forget(dev);
        self.registry.identify_by_birth(dev, false);
        self.registry.remote_volume(dev, false);
        let inodes = self
            .registry
            .release_device(dev, |id| self.open_cache.evict(id));
        let open_files = self.open_cache.evict_device(dev);
        if inodes + open_files > 0 {
            tracing::info!(dev, inodes, open_files, "let go of a volume being ejected");
        }
        inodes + open_files
    }

    fn relieve_device(&self, dev: i64) -> usize {
        let inodes = self
            .registry
            .release_device(dev, |id| self.open_cache.evict(id));
        inodes + self.open_cache.evict_remote(dev)
    }

    fn relieve_system(&self) -> usize {
        self.registry.relieve_system(|id| self.open_cache.evict(id))
    }

    fn reclaim_unless(&self, asking: &Registry) {
        if !std::ptr::eq(Arc::as_ptr(&self.registry), asking) {
            self.registry.reclaim_if_over_budget();
        }
    }
}

pub struct Server {
    root: PathBuf,
    root_dev: i64,
    registry: Arc<Registry>,
    /// The identity every syscall actually runs as.
    host_uid: u32,
    host_gid: u32,
    /// Negotiated at INIT, and read by READ to bound a reply.
    max_write: AtomicU32,
    /// Which of the share's volumes serve `/.vol` identity paths.
    volfs: Arc<Volfs>,
    /// What each of the share's volumes is.
    volumes: Arc<Volumes>,
    /// How many more requests to log in order. See [`Server::trace`].
    trace_left: AtomicUsize,
    /// How long the guest may believe what we tell it.
    policy: Arc<Policy>,
    /// Invalidations waiting to be carried to the guest.
    notifications: Arc<crate::notify::Sink>,
    /// Descriptors held on the guest's behalf, since it no longer reports its
    /// opens. See [`crate::opencache`]. Shared with apply-queue jobs, which
    /// register a pending create's descriptor here once it exists.
    open_cache: Arc<OpenCache>,
    /// What the pool asks to let go of a volume being ejected; enrolled
    /// there weakly, so it lives exactly as long as the share.
    _hold: Arc<Hold>,
    /// The machine's shares, which a network volume's server refusing an
    /// open asks to let go of what they hold there ([`crate::remote`]).
    pool: crate::inode::Pool,
    /// Opcode counters, off unless asked for.
    stats: Stats,
    /// Set on the share that carries Rosetta. See [`Server::serve_rosetta`].
    rosetta: Option<Rosetta>,
    /// The ordered queue that applies acknowledged mutations. See
    /// [`crate::apply`] for the promises it keeps.
    apply: std::sync::Arc<crate::apply::Apply>,
    /// Creates acknowledged and not yet queued — the job and the directory
    /// it changes, by the nodeid promised. See [`Server::materialize`].
    deferred: std::sync::Arc<Holding>,
    /// The thread that keeps the grace period: a held create nothing has
    /// forced is queued by it once it is older than [`HOLD_GRACE`].
    settler_stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    settler: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    /// `LIGHTER_FS_DEFER_CREATE=0` queues creates at once, as before they
    /// were held back; `LIGHTER_FS_PARK_CREATES=0` binds them with a
    /// metadata descriptor even at a full share. Kill switches for
    /// bisecting a regression by environment rather than by rebuild.
    defer_creates: bool,
    park_creates: bool,
    copy_max: u64,
    /// `LIGHTER_FS_DEBUG_LISTING=1`: log every listing an overlay changed.
    debug_listing: bool,
    /// Read once: `env::var` takes the process environment lock, and a
    /// negative lookup — most of what module resolution does — is hot.
    debug_enoent: bool,
    /// One name to narrate every step for (`LIGHTER_FS_DEBUG_NAME`).
    debug_name: Option<Vec<u8>>,
    /// Whether extended attributes are served at all (`LIGHTER_FS_XATTR=0`
    /// disclaims them, see `dispatch`).
    xattrs: bool,
    /// Whether anything on this share has a container owner recorded
    /// ([`crate::ownership`]). Until it does, no reply reads a record. A
    /// share whose root cannot carry the marker (`/Users` and `/Volumes` are
    /// root's) reads them from the start: otherwise every owner recorded in
    /// it read as root after a restart, until the next chown.
    ownership: Arc<AtomicBool>,
    /// Keeps container permissions on network shares. See [`Modes`].
    modes: Arc<Modes>,
    /// The host watcher that keeps the policy honest.
    ///
    /// Held rather than used: dropping it stops the stream, after which every
    /// answer would be cached for its full timeout with nothing to shorten it.
    /// `None` means FSEvents refused to start, and the server falls back to
    /// exact coherence rather than to a timeout it cannot invalidate.
    _watcher: Option<Watcher>,
}

/// A sentinel errno inside `entry_from`: the reference closure declining to
/// open a descriptor because the share is at its budget and the file will be
/// registered parked instead. Never reaches the guest.
const PARK_ON_ENTRY: i32 = -1;

/// A handle for one operation on an inode, verified: the `At` form has been
/// checked to still name this inode, so a `chmod` through it cannot land on
/// a file the Mac has since given the name to.
enum Via {
    /// A descriptor the caller already held, typically from the open cache.
    Raw(std::os::fd::RawFd),
    Fd(Reference),
    At(Reference, CString),
}

fn via(inode: &Inode) -> Result<Via, i32> {
    match inode.locate()? {
        Located::Fd(fd) => Ok(Via::Fd(fd)),
        Located::At(parent, name) => match sys::stat_at(parent.raw_fd(), &name) {
            Ok(st) if st.st_ino == inode.ino() && st.st_dev as i64 == inode.dev() => {
                Ok(Via::At(parent, name))
            }
            _ => Ok(Via::Fd(inode.reference()?)),
        },
    }
}

/// Opens an inode for I/O with flags in the guest's numbering.
///
/// Through its parent and name where it has no descriptor of its own, and
/// through the descriptor's own directory for a listing; the reopen by
/// identity path — a walk of `/.vol/dev/ino` — is what every other case
/// used to cost, resident or not.
/// Runs an extended-attribute write or removal on `path`, which macOS refuses
/// with EACCES on an entry without its owner-write bit, even to its owner and
/// through a descriptor open for writing. git's 0444 objects, `mkdir -m 555`
/// and a chown of a read-only file all need one (issue #48), so on that
/// refusal the bit is added for one retry and the mode put back. Only the
/// refusal pays: every other call is the one syscall it was.
fn with_owner_write<T>(path: &CStr, op: impl Fn() -> Result<T, i32>) -> Result<T, i32> {
    match op() {
        Err(errno) if errno == linux::EACCES => {}
        done => return done,
    }
    let mode = sys::stat_at(libc::AT_FDCWD, path)?.st_mode as u32 & 0o7777;
    if mode & 0o200 != 0 {
        return Err(linux::EACCES);
    }
    sys::chmod_at(libc::AT_FDCWD, path, mode | 0o200)?;
    let done = op();
    sys::chmod_at(libc::AT_FDCWD, path, mode)?;
    done
}

/// [`with_owner_write`] through a descriptor, for the keeping of bits on a
/// file the server holds open: a directory made 0151 has its read and search
/// bits on the Mac ([`servable`]) and not its write bit.
fn with_owner_write_fd<T>(fd: RawFd, op: impl Fn() -> Result<T, i32>) -> Result<T, i32> {
    match op() {
        Err(errno) if errno == linux::EACCES => {}
        done => return done,
    }
    let mode = sys::stat_fd(fd)?.st_mode as u32 & 0o7777;
    if mode & 0o200 != 0 {
        return Err(linux::EACCES);
    }
    sys::chmod_fd(fd, mode | 0o200)?;
    let done = op();
    sys::chmod_fd(fd, mode)?;
    done
}

/// The bits a host file is given for `mode`, the bits the guest asked for:
/// the owner read and search on a directory, read on a file, added where the
/// guest left them out. The server works as the Mac user and needs them to
/// serve the file at all: a directory it cannot read or search cannot be
/// registered, listed or reached through, and a container's root, which a
/// local disk lets do anything, met EACCES making `mkdir -m 0151` (pjdfstest
/// had 26 such failures in mkdir alone). The guest's bits are kept in the
/// ownership record instead ([`lifted`]), and only these: a read-only file or
/// directory (0444, 0555) is read-only on the Mac too, as git's objects and
/// Go's module cache are meant to be.
fn servable(mode: u32, is_dir: bool) -> u32 {
    mode | if is_dir { 0o500 } else { 0o400 }
}

/// Whether `mode` is not one the host file can have ([`servable`]), so the
/// guest's bits are kept in the record and read from it.
fn lifted(mode: u32, is_dir: bool) -> bool {
    servable(mode & 0o7777, is_dir) != mode & 0o7777
}

/// A stat's birth time, for the registry to tell files apart by where their
/// numbers alone cannot ([`Registry::identified`]).
fn birth(st: &libc::stat) -> Option<(i64, i64)> {
    Some((st.st_birthtime, st.st_birthtime_nsec))
}

/// Gives what an SMB share holds as `.smbdelete…` in a directory being
/// removed up to a second to go: a file deleted while a descriptor on it was
/// open, which macOS's SMB client keeps under that name until it closes. A
/// container's file deleted with nothing open on it is closed here once the
/// guest forgets it, which follows the unlink and can follow an `rmdir`
/// straight behind it: Postgres, removing its sorts' temporary directories,
/// found them not empty about once in four runs. A file something still has
/// open stays, and the rmdir fails as it would on the Mac.
fn await_smb_deletes(list: impl Fn() -> Result<Vec<sys::DirEntry>, i32>) {
    for _ in 0..100 {
        let waiting =
            list().is_ok_and(|entries| entries.iter().any(|e| e.name.starts_with(b".smbdelete")));
        if !waiting {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A directory's entries, by its parent and name.
fn listing_at(parent: &Inode, name: &CStr) -> Result<Vec<sys::DirEntry>, i32> {
    let fd = parent.under_name(name, |dir, at| {
        sys::openat_path(dir, at, LINUX_O_DIRECTORY, 0)
    })?;
    sys::Dir::from_fd(fd)?.read_all()
}

/// Sets one of our records, replacing one the server will not overwrite.
///
/// Samba stores a dot-file as hidden once its times are set (`hide dot
/// files` with `store dos attributes`, a QNAP's defaults), and SMB refuses to
/// overwrite any part of a hidden file, an extended attribute's stream
/// included, unless the request says it is hidden, which the Mac's client
/// does not: Borg Backup Server's chown of its `.ownership` failed with
/// EACCES, and so does `xattr -w` from the Mac. Removed first, the record is
/// created rather than overwritten, which the server allows.
fn set_ours(
    set: impl Fn() -> Result<(), i32>,
    remove: impl Fn() -> Result<(), i32>,
) -> Result<(), i32> {
    match set() {
        Err(errno) if errno == linux::EACCES => match remove() {
            Ok(()) => set(),
            Err(_) => Err(errno),
        },
        done => done,
    }
}

fn open_inode(inode: &Inode, linux_flags: u32) -> Result<std::os::fd::OwnedFd, i32> {
    match inode.locate()? {
        Located::Fd(fd) if inode.is_dir => sys::open_directory_self(fd.raw_fd()),
        Located::Fd(fd) => sys::reopen(fd.raw_fd(), linux_flags, 0, inode.born().is_none()),
        Located::At(parent, name) => {
            // A file on a network volume is opened by its whole path, as one
            // with a descriptor of its own always was (`sys::reopen`). Opened
            // by name under its directory instead, the first read of each
            // photo took 43 ms in a machine launchd had started from an ad-hoc
            // build, where 0.13.6, opening by path, took 0.2 ms; from Terminal
            // both took under a millisecond. macOS asks whether the process
            // may read a network volume as each file is opened, and the time
            // the answer takes depends on who asks and how the file is named.
            let opened = if inode.remote().is_some() {
                sys::path_of(parent.raw_fd()).and_then(|dir| {
                    use std::os::unix::ffi::OsStrExt;
                    let path = dir.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
                    sys::open_path(&path, linux_flags | LINUX_O_NOFOLLOW, 0)
                })
            } else {
                sys::openat_path(parent.raw_fd(), &name, linux_flags | LINUX_O_NOFOLLOW, 0)
            };
            let opened = opened.and_then(|fd| {
                let st = sys::stat_fd(fd.as_raw_fd())?;
                if st.st_ino == inode.ino() && st.st_dev as i64 == inode.dev() {
                    Ok(fd)
                } else {
                    Err(linux::ESTALE)
                }
            });
            match opened {
                Ok(fd) => Ok(fd),
                // Its server is out of handles, or the Mac's file table is
                // full: asking by another door would only ask again
                // ([`crate::remote`], [`crate::inode::Inode::refuses`]).
                Err(errno) if inode.refuses(errno) => Err(errno),
                // The name has moved on; the file may not have. Anything else
                // (EACCES, EROFS) is the file's own answer, and asking it by
                // identity would only hear it again: a read-write open of a
                // read-only file, which an open notice tries first, cost a
                // second open, a round trip each on a network volume.
                Err(errno)
                    if errno != linux::ENOENT
                        && errno != linux::ESTALE
                        && errno != linux::ENOTDIR
                        && errno != linux::ELOOP =>
                {
                    Err(errno)
                }
                Err(_) => sys::reopen(
                    inode.reference()?.raw_fd(),
                    linux_flags,
                    0,
                    inode.born().is_none(),
                ),
            }
        }
    }
}

impl Server {
    /// Opens `root` and prepares to serve it.
    pub fn new(root: &Path) -> std::io::Result<Server> {
        Server::with_timings(
            root,
            Timings::from_env_over(Timings::POLLED),
            Timings::from_env_over(Timings::PUSHED),
        )
    }

    /// Opens `root` with explicit caching policies for both cases: what may be
    /// promised when the guest cannot be corrected, and what may be promised
    /// when it can.
    pub fn with_timings(root: &Path, polled: Timings, pushed: Timings) -> std::io::Result<Server> {
        Server::in_pool(root, polled, pushed, &crate::inode::Pool::default())
    }

    /// Opens `root` to count its descriptors into `pool`, against one budget
    /// with the process's other shares.
    pub fn new_in_pool(root: &Path, pool: &crate::inode::Pool) -> std::io::Result<Server> {
        Server::in_pool(
            root,
            Timings::from_env_over(Timings::POLLED),
            Timings::from_env_over(Timings::PUSHED),
            pool,
        )
    }

    fn in_pool(
        root: &Path,
        polled: Timings,
        pushed: Timings,
        pool: &crate::inode::Pool,
    ) -> std::io::Result<Server> {
        // A share holds a descriptor per remembered inode and per open file,
        // and macOS starts every process at 256 of them.
        let descriptors = sys::raise_file_limit();
        let fd = sys::open_root(root).map_err(std::io::Error::from_raw_os_error)?;
        let st = sys::stat_fd(fd.as_raw_fd()).map_err(std::io::Error::from_raw_os_error)?;
        let (dev, ino) = (st.st_dev as i64, st.st_ino);
        // SAFETY: both take no arguments and cannot fail.
        let (host_uid, host_gid) = unsafe { (libc::geteuid(), libc::getegid()) };

        // Caching is only defensible because the watcher can withdraw it. If
        // the stream will not start, the timeouts go to zero rather than
        // becoming promises that nothing is able to take back.
        let registry = Arc::new(Registry::in_pool(fd, dev, ino, pool));
        let sink = Arc::new(crate::notify::Sink::new());
        let policy = Arc::new(Policy::new(polled, pushed));
        let watcher = if polled.caching() || pushed.caching() {
            match Watcher::start(
                root,
                // How long FSEvents may hold a change back to coalesce it.
                // The guest finds a file the Mac just made by looking it up,
                // which is answered from the disk at once, while a change to
                // a file it has cached reaches it only through this stream:
                // a Mac program that wrote a file and then a marker beside
                // it had a container, waiting for the marker, read the old
                // contents for as long as the change was held back. At 10 ms
                // a probe of exactly that saw them one boot in five; at 1 ms,
                // none in five, and the Mac touching 20,000 watched files cost
                // the VM no more.
                std::time::Duration::from_millis(1),
                Box::new(Invalidator::new(
                    root,
                    policy.clone(),
                    registry.clone(),
                    sink.clone(),
                )),
            ) {
                Ok(started) => Some(started),
                Err(why) => {
                    tracing::warn!(%why, "cannot watch the host; serving with no caching at all");
                    None
                }
            }
        } else {
            None
        };
        // Caching is only defensible because the watcher can withdraw it.
        let policy = if watcher.is_none() {
            Arc::new(Policy::fixed(Timings::NONE))
        } else {
            policy
        };

        tracing::info!(
            root = %root.display(),
            attr_ms = policy.timings().attr.as_millis(),
            entry_ms = policy.timings().entry_file.as_millis(),
            dir_entry_ms = policy.timings().entry_dir.as_millis(),
            watched = watcher.is_some(),
            descriptors,
            "share opened"
        );
        let open_cache = Arc::new(OpenCache::new());
        registry.on_forget(Box::new({
            let open_cache = open_cache.clone();
            move |id| open_cache.evict(id)
        }));
        let volfs = Arc::new(Volfs::default());
        // The share's own volume is known from the start, so the common case
        // is served on the vCPU from the first request.
        let volumes = Arc::new(Volumes::default());
        if let Ok(root_dir) = std::fs::File::open(root) {
            use std::os::fd::AsRawFd;
            volumes.learn(dev, root_dir.as_raw_fd(), &registry);
        }
        let hold = Arc::new(Hold {
            registry: registry.clone(),
            open_cache: open_cache.clone(),
            volfs: volfs.clone(),
            volumes: volumes.clone(),
        });
        pool.enroll(Arc::downgrade(&hold) as std::sync::Weak<dyn crate::inode::Release>);
        let apply = std::sync::Arc::new(crate::apply::Apply::start(root.to_path_buf()));
        let deferred = std::sync::Arc::new(Holding::default());
        let park_creates = std::env::var("LIGHTER_FS_PARK_CREATES").as_deref() != Ok("0");
        let settler_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let settler = {
            let holding = deferred.clone();
            let apply = apply.clone();
            let registry = registry.clone();
            let open_cache = open_cache.clone();
            let stop = settler_stop.clone();
            std::thread::Builder::new()
                .name("fs-settler".into())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        {
                            let mut map = holding.map.lock().expect("held creates poisoned");
                            while map.is_empty() && !stop.load(Ordering::Relaxed) {
                                map = holding.wake.wait(map).expect("held creates poisoned");
                            }
                        }
                        std::thread::sleep(HOLD_GRACE / 2);
                        if holding
                            .map
                            .lock()
                            .expect("held creates poisoned")
                            .is_empty()
                        {
                            continue;
                        }
                        materialize_stale(&holding, &apply, &registry, &open_cache, park_creates);
                    }
                })
                .expect("failed to spawn the filesystem settler thread")
        };
        let ownership = Arc::new(AtomicBool::new(
            std::ffi::CString::new(root.as_os_str().as_encoded_bytes())
                .ok()
                .is_some_and(|root| {
                    sys::get_xattr(&root, crate::ownership::MARKER, &mut []).is_ok()
                        || sys::access(&root, libc::W_OK as u32).is_err()
                }),
        ));
        let modes = Arc::new(Modes {
            root: root.to_path_buf(),
            ownership: ownership.clone(),
            registry: registry.clone(),
            warned: AtomicBool::new(false),
        });
        Ok(Server {
            root: root.to_path_buf(),
            root_dev: dev,
            registry,
            host_uid,
            host_gid,
            max_write: AtomicU32::new(MAX_WRITE),
            volfs,
            volumes,
            trace_left: AtomicUsize::new(
                std::env::var("LIGHTER_FS_TRACE")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0),
            ),
            policy,
            notifications: sink,
            open_cache,
            _hold: hold,
            pool: pool.clone(),
            stats: Stats::new(),
            rosetta: None,
            apply,
            deferred,
            defer_creates: std::env::var("LIGHTER_FS_DEFER_CREATE").as_deref() != Ok("0"),
            park_creates,
            copy_max: copy_instead_of_clone_max(),
            debug_listing: std::env::var("LIGHTER_FS_DEBUG_LISTING").as_deref() == Ok("1"),
            debug_enoent: std::env::var("LIGHTER_FS_DEBUG_ENOENT").as_deref() == Ok("1"),
            debug_name: std::env::var("LIGHTER_FS_DEBUG_NAME")
                .ok()
                .map(|n| n.into_bytes()),
            xattrs: std::env::var("LIGHTER_FS_XATTR").as_deref() != Ok("0"),
            ownership,
            modes,
            settler_stop,
            settler: std::sync::Mutex::new(Some(settler)),
            _watcher: watcher,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Takes the share's own volume for a network share, so that tests can
    /// reach what only a NAS otherwise would ([`Modes`]).
    #[doc(hidden)]
    pub fn assume_network_share(&self) {
        self.registry.identify_by_birth(self.root_dev, true);
        self.registry.remote_volume(self.root_dev, true);
        self.volumes.0.write().expect("volumes poisoned").insert(
            self.root_dev,
            Volume {
                local: false,
                permissions: true,
            },
        );
    }

    /// Invalidations waiting for the transport to carry them.
    pub fn notifications(&self) -> &Arc<crate::notify::Sink> {
        &self.notifications
    }

    /// Records whether the guest negotiated the notification queue, which is
    /// what decides how long anything may be cached.
    pub fn set_push_invalidation(&self, available: bool) {
        self.policy.set_pushing(available);
    }

    /// Whether `request` may wait on something other than this Mac: true
    /// unless the volume of the inode it names is known to be local, and the
    /// inode is not a directory a network volume is mounted in (a lookup or
    /// a listing there reaches the mount point, [`crate::mounts`]). Cheap and
    /// touching no volume, since it is asked on the vCPU deciding whether to
    /// serve the request itself.
    ///
    /// A FORGET is weighed by every inode it names: forgetting the last
    /// lookup closes the descriptors held for the file, and on a network
    /// volume a close is a round trip to its server.
    pub fn may_block(&self, request: &[u8]) -> bool {
        let Some(header) = InHeader::parse(request) else {
            return true;
        };
        match header.opcode {
            op::INTERRUPT => false,
            op::BATCH_FORGET => {
                let end = (header.len as usize)
                    .min(request.len())
                    .max(fuse::IN_HEADER_LEN);
                let body = &request[fuse::IN_HEADER_LEN..end];
                let Some(count) = get_u32(body, 0) else {
                    return false;
                };
                (0..count as usize)
                    .map_while(|index| get_u64(body, 8 + index * 16))
                    .any(|nodeid| !self.surely_local(nodeid))
            }
            // Its header names the root; what it opens are the files in its
            // body. Each one the guest has kept open is opened to be held,
            // and one on a network volume opened on the vCPU stopped it on
            // the server: where that server was Samba in the guest itself,
            // reached through a published port, the Mac's client waited for
            // it, gave up and dropped the session, and m16's library walk
            // read 4,000 photos as "Socket not connected".
            op::LIGHTER_NOTICES => {
                let end = (header.len as usize)
                    .min(request.len())
                    .max(fuse::IN_HEADER_LEN);
                request[fuse::IN_HEADER_LEN..end]
                    .as_chunks::<16>()
                    .0
                    .iter()
                    .any(|entry| {
                        let nodeid = u64::from_le_bytes(entry[..8].try_into().expect("eight"));
                        !self.surely_local(nodeid)
                    })
            }
            _ => !self.surely_local(header.nodeid),
        }
    }

    /// Whether a request on `nodeid` is known to stay on this Mac.
    fn surely_local(&self, nodeid: u64) -> bool {
        self.registry.get(nodeid).is_some_and(|inode| {
            self.volumes
                .known(inode.dev())
                .is_some_and(|volume| volume.local)
                && !crate::mounts::holds_network_mount(inode.dev(), inode.ino())
        })
    }

    /// Answers a request without serving it: `EIO`, in place of a wait on a
    /// network volume that has stopped answering. Nothing it asked for has
    /// happened. A FORGET has no reply and is dropped, its inode left
    /// referenced: forgetting may close a descriptor on that very volume.
    pub fn refuse(&self, request: &[u8], sink: &mut dyn Sink) -> usize {
        let Some(header) = InHeader::parse(request) else {
            return 0;
        };
        match header.opcode {
            op::FORGET | op::BATCH_FORGET => 0,
            _ => write_error(sink, header.unique, linux::EIO),
        }
    }

    /// Handles one request, writing the reply into `sink`.
    ///
    /// Returns how many bytes were written, which is zero for the operations
    /// that have no reply at all.
    pub fn dispatch(&self, request: &[u8], sink: &mut dyn Sink) -> usize {
        let Some(header) = InHeader::parse(request) else {
            // Once per server, not per request: a guest whose queue layout
            // disagrees with ours delivers these by the million, and a warn
            // apiece turns a protocol bug into a full disk.
            static SHORT: std::sync::Once = std::sync::Once::new();
            SHORT.call_once(|| {
                tracing::warn!(
                    len = request.len(),
                    "fuse request shorter than its header (reported once; \
                     later occurrences are counted silently)"
                );
            });
            return 0;
        };
        // Ops revive parked descriptors without inserting anything, so the
        // budget has to be re-checked here, not only on insert. One atomic
        // load when the share is under budget.
        self.registry.reclaim_if_over_budget();
        // A volume not yet known is learned here, on the worker the request
        // went to because it was not known (see [`Server::may_block`]).
        if let Some(inode) = self.registry.get(header.nodeid)
            && self.volumes.known(inode.dev()).is_none()
            && let Ok(held) = inode.reference()
        {
            self.volumes
                .learn(inode.dev(), held.raw_fd(), &self.registry);
        }
        // The header's own length field bounds the body; a guest that lied
        // about it must not let us read the tail of the previous request.
        let end = (header.len as usize)
            .min(request.len())
            .max(fuse::IN_HEADER_LEN);
        let body = &request[fuse::IN_HEADER_LEN..end];

        // FORGET is the only shape with no reply: the guest sends no writable
        // descriptor for it, so writing one would corrupt the ring.
        match header.opcode {
            op::FORGET => {
                if let Some(count) = get_u64(body, 0) {
                    self.forget(header.nodeid, count);
                }
                if self.stats.enabled() {
                    self.stats.record(op::FORGET, std::time::Duration::ZERO);
                }
                return 0;
            }
            op::BATCH_FORGET => {
                self.batch_forget(body);
                if self.stats.enabled() {
                    self.stats
                        .record(op::BATCH_FORGET, std::time::Duration::ZERO);
                }
                return 0;
            }
            _ => {}
        }

        let traced = self.trace_take();
        let started = self.stats.enabled().then(|| {
            self.stats.enter();
            std::time::Instant::now()
        });
        let mut outcome = self.handle(&header, body, sink.capacity());
        if let Err(errno) = outcome
            && let Some(shortage) =
                crate::inode::Shortage::of(errno, self.remote_dev(header.nodeid))
        {
            // Whatever this request needed opened was refused for want of
            // room: on a network volume's server, whose handles every share
            // then lets go of, or in the Mac's own file table, which every
            // share of the machine then lets go of. A request that only reads
            // is served again, once, against the room that made. One that
            // changes something is answered as it was: it may have done part
            // of its work, and the guest's retry is the one that knows.
            let closed = self.pool.relieve(shortage, errno);
            if retries_on_refusal(header.opcode) {
                outcome = self.handle(&header, body, sink.capacity());
            }
            tracing::debug!(
                ?shortage,
                errno,
                closed,
                op = crate::stats::name(header.opcode),
                again = ?outcome.as_ref().err(),
                "an open refused for want of room"
            );
        }
        if traced {
            self.trace(&header, body, &outcome);
        }
        if let Err(errno) = &outcome
            && *errno == linux::ESTALE
            && self.stats.enabled()
        {
            tracing::warn!(
                op = crate::stats::name(header.opcode),
                opcode = header.opcode,
                nodeid = header.nodeid,
                valid = format_args!("{:#x}", get_u32(body, 0).unwrap_or(0)),
                "ESTALE returned"
            );
        }
        if header.opcode == op::LIGHTER_CLONE
            && let Err(errno) = &outcome
        {
            // A refused clone turns a whole install from clones into
            // hardlinks — pnpm decides on the first one — so a refusal is
            // never silent.
            tracing::warn!(errno, nodeid = header.nodeid, "LIGHTER_CLONE refused");
        }
        let written = match outcome {
            Ok(Reply::Bytes(payload)) => {
                let len = fuse::OUT_HEADER_LEN + payload.len();
                if len > sink.capacity() {
                    // The guest sized the reply buffer, so this can only happen
                    // if we misjudged a bound. Reporting it as EIO is honest;
                    // writing past the chain would be memory corruption.
                    tracing::error!(
                        opcode = header.opcode,
                        len,
                        capacity = sink.capacity(),
                        "reply does not fit the buffer the guest supplied"
                    );
                    write_error(sink, header.unique, linux::EIO)
                } else if sink.write(&out_header(len, 0, header.unique)).is_err()
                    || sink.write(&payload).is_err()
                {
                    0
                } else {
                    len
                }
            }
            Ok(Reply::File { file, offset, len }) => {
                // The body first, then the header it is measured by: the
                // guest's driver takes the reply's length from the header
                // and nothing else, and reads neither until the chain is
                // returned.
                if sink
                    .write(&out_header(fuse::OUT_HEADER_LEN, 0, header.unique))
                    .is_err()
                {
                    0
                } else {
                    match sink.fill(file.fd.as_raw_fd(), offset, len) {
                        Ok(read) => {
                            let len = fuse::OUT_HEADER_LEN + read;
                            if sink
                                .rewrite_head(&out_header(len, 0, header.unique))
                                .is_err()
                            {
                                0
                            } else {
                                len
                            }
                        }
                        Err(FillError::Full) => {
                            tracing::error!(
                                len,
                                capacity = sink.capacity(),
                                "read reply does not fit the buffer the guest supplied"
                            );
                            rewrite_error(sink, header.unique, linux::EIO)
                        }
                        Err(FillError::Read(errno)) => rewrite_error(sink, header.unique, errno),
                    }
                }
            }
            Err(code) => write_error(sink, header.unique, code),
        };
        if let Some(started) = started {
            self.stats.record(header.opcode, started.elapsed());
            self.stats.exit();
        }
        written
    }

    /// The network volume a request's inode is on, if it is on one. Asked
    /// by device rather than of the inode, which records only what was known
    /// when it was made: a mount point's own directory is made before its
    /// volume is learned.
    fn remote_dev(&self, nodeid: u64) -> Option<i64> {
        let dev = self.registry.get(self.resolve(nodeid))?.dev();
        self.registry.remote(dev).map(|_| dev)
    }

    /// Everything with a reply.
    fn handle(&self, header: &InHeader, body: &[u8], capacity: usize) -> Result<Reply, i32> {
        let nodeid = self.resolve(header.nodeid);
        if header.opcode == op::READ {
            return self.read(nodeid, body, capacity);
        }
        self.handle_bytes(nodeid, header, body, capacity)
            .map(Reply::Bytes)
    }

    /// Everything with a reply that is assembled on the host.
    fn handle_bytes(
        &self,
        nodeid: u64,
        header: &InHeader,
        body: &[u8],
        capacity: usize,
    ) -> Result<Vec<u8>, i32> {
        match header.opcode {
            op::INIT => self.init(body),
            op::SYNCFS => {
                // `sync` on the share is the settling point for everything
                // acknowledged: after it returns, the host answers for all
                // of it.
                self.materialize_all();
                self.apply.drain();
                Ok(Vec::new())
            }
            // Likewise: a flush that can only ever succeed is a round trip on
            // every `close`, and the kernel will stop sending them if told
            // once that we do not implement it.
            op::FLUSH => Err(linux::ENOSYS),
            op::DESTROY => {
                self.materialize_all();
                self.apply.drain();
                self.log_stats();
                Ok(Vec::new())
            }
            op::LOOKUP => self.lookup(nodeid, body),
            op::GETATTR => self.getattr(nodeid, body),
            op::SETATTR => self.setattr(nodeid, body),
            op::READLINK => self.readlink(nodeid),
            op::SYMLINK => self.symlink(nodeid, body),
            op::MKNOD => self.mknod(nodeid, body),
            op::MKDIR => self.mkdir(nodeid, body),
            op::UNLINK => self.unlink(nodeid, body, false),
            op::RMDIR => self.unlink(nodeid, body, true),
            op::RENAME => self.rename(nodeid, body, false),
            op::RENAME2 => self.rename(nodeid, body, true),
            op::LINK => self.link(nodeid, body),
            // Answering ENOSYS here is not a refusal, it is a negotiation:
            // Linux records it once and thereafter opens, closes and flushes a
            // file without telling us. See `crate::opencache` for what that
            // buys and what it costs.
            op::OPEN | op::OPENDIR => Err(linux::ENOSYS),

            op::CREATE => self.create(nodeid, body),
            op::LIGHTER_CLONE => self.clone_over(header.nodeid, body),
            op::LIGHTER_NOTICES => self.notices(body),
            op::WRITE => self.write(nodeid, body),
            op::STATFS => self.statfs(),
            // Never sent once OPEN has answered ENOSYS; nothing holds an `fh`.
            op::RELEASE | op::RELEASEDIR => Ok(Vec::new()),
            op::FSYNC | op::FSYNCDIR => self.fsync(nodeid, body),
            op::READDIR => self.readdir(nodeid, body, capacity, false),
            op::READDIRPLUS => self.readdir(nodeid, body, capacity, true),
            op::ACCESS => self.access(nodeid, body),
            op::LSEEK => self.lseek(nodeid, body),
            op::FALLOCATE => self.fallocate(nodeid, body),
            // ENOSYS to any of these is a negotiation, not an error: the
            // kernel remembers it and answers every later call of that kind
            // itself, EOPNOTSUPP, with no request made. Measured on pnpm:
            // a quarter of a million getxattr requests per install, nearly
            // all of them the kernel asking for security.capability before
            // a chmod, chown or truncate so it can strip privileges.
            op::GETXATTR | op::SETXATTR | op::LISTXATTR | op::REMOVEXATTR if !self.xattrs => {
                Err(linux::ENOSYS)
            }
            op::GETXATTR => self.getxattr(nodeid, body),
            op::SETXATTR => self.setxattr(nodeid, body),
            op::LISTXATTR => self.listxattr(nodeid, body),
            op::REMOVEXATTR => self.removexattr(nodeid, body),
            // Everything below is answered by the guest's own fallback path
            // once it knows we do not implement it. Answering ENOSYS is how it
            // learns, and for most of these the kernel then stops asking.
            op::IOCTL => self.ioctl(nodeid, body),
            _ => Err(linux::ENOSYS),
        }
    }

    /// Logs the first few requests, in order, when `LIGHTER_FS_TRACE` is set.
    ///
    /// The histogram says a package install sends two GETATTRs per created
    /// file; only the sequence says whether they come before the create, after
    /// the close, or from something else entirely — and that is the difference
    /// between a guest patch that removes them and one that does nothing.
    fn trace_take(&self) -> bool {
        let left = self.trace_left.load(Ordering::Relaxed);
        left != 0
            && self
                .trace_left
                .compare_exchange(left, left - 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
    }

    fn trace(&self, header: &fuse::InHeader, body: &[u8], outcome: &Result<Reply, i32>) {
        // The name, for the operations that carry one, at the offset each
        // request format keeps it.
        let name_at = |skip: usize| {
            body.get(skip..)
                .and_then(|rest| get_name(rest))
                .map(|(name, _)| String::from_utf8_lossy(name).into_owned())
                .unwrap_or_default()
        };
        let name = match header.opcode {
            op::LOOKUP | op::UNLINK | op::RMDIR => name_at(0),
            op::MKDIR | op::SYMLINK | op::RENAME | op::LINK => name_at(8),
            op::CREATE => name_at(16),
            _ => String::new(),
        };
        let errno = match outcome {
            Ok(_) => 0,
            Err(errno) => *errno,
        };
        tracing::info!(
            op = crate::stats::name(header.opcode),
            nodeid = header.nodeid,
            name = %name,
            errno,
            "FSTRACE"
        );
    }

    /// Whether opcode counting is on.
    /// How many metadata descriptors the share holds, and the most it may.
    ///
    /// Diagnostics, and the thing a test has to be able to see: a reclaim that
    /// silently frees nothing looks exactly like one that was never needed.
    pub fn descriptor_usage(&self) -> (usize, usize) {
        self.registry.descriptor_usage()
    }

    /// How many parked inodes this server's pool has revived because a
    /// request needed one ([`crate::inode::Pool::revived_on_demand`]).
    pub fn revived_on_demand(&self) -> u64 {
        self.registry.revived_on_demand()
    }

    /// Of [`Server::revived_on_demand`], the directories.
    pub fn dirs_revived_on_demand(&self) -> u64 {
        self.registry.dirs_revived_on_demand()
    }

    pub fn stats_enabled(&self) -> bool {
        self.stats.enabled()
    }

    /// Pins every queued job in place, and lets them go. Tests.
    pub fn hold_apply(&self) {
        self.apply.hold();
    }

    pub fn release_apply(&self) {
        self.apply.release();
    }

    /// How many inodes the registry holds. Diagnostics and tests.
    pub fn live_inodes(&self) -> usize {
        self.registry.inode_count()
    }

    /// Prints the opcode histogram, if one was being kept.
    pub fn log_stats(&self) {
        tracing::info!(
            reopens = crate::inode::REOPENS.load(Ordering::Relaxed),
            descriptors = self.registry.descriptors(),
            inodes = self.live_inodes(),
            "FSSTATS parked"
        );
        if self.stats.enabled() {
            let (open, budget) = self.registry.descriptor_usage();
            tracing::info!(
                open,
                budget,
                inodes = self.registry.inode_count(),
                queued = self.apply.depth(),
                "FSSTATE"
            );
            for line in self.stats.report().lines() {
                tracing::info!("{line}");
            }
            for line in self.apply.report().lines() {
                tracing::info!("{line}");
            }
            for (i, why) in MATERIALIZE_WHY.iter().enumerate() {
                let n = MATERIALIZE_N[i].swap(0, Ordering::Relaxed);
                if n > 0 {
                    tracing::info!("MATERIALIZE {why:12} n={n}");
                }
            }
            self.stats.reset();
        }
    }

    // --- setup ------------------------------------------------------------

    fn init(&self, body: &[u8]) -> Result<Vec<u8>, i32> {
        let major = get_u32(body, 0).ok_or(linux::EINVAL)?;
        let minor = get_u32(body, 4).ok_or(linux::EINVAL)?;
        let max_readahead = get_u32(body, 8).unwrap_or(128 * 1024);
        let offered = get_u32(body, 12).unwrap_or(0);
        if major < 7 {
            tracing::error!(major, minor, "guest speaks a FUSE version we cannot");
            return Err(linux::EPROTO);
        }

        // Everything we are willing to do, intersected with what the guest
        // offered.
        //
        // Notably absent is WRITEBACK_CACHE. It would make writes faster, and
        // it is the wrong trade: it buffers the guest's writes in the guest and
        // hands the guest ownership of size and mtime, so a file a container
        // has written is not on the Mac until some later flush. That is the one
        // direction of coherence that must stay exact — you save in the editor,
        // you run the tests; you do not want the reverse to need a sync.
        //
        // SETXATTR_EXT is absent for a different reason: it changes a
        // structure's size on the wire, and the parser relies on its absence.
        // ATOMIC_O_TRUNC is deliberately absent, and not for the usual
        // reason. This server answers OPEN with ENOSYS — three round trips
        // deleted per file — and ATOMIC_O_TRUNC tells the kernel to entrust
        // truncation to the OPEN request. Together those made open(O_TRUNC)
        // silently not truncate: a dense overwrite masks it, and a sparse
        // copy or a shrinking rewrite quietly keeps the old file's bytes in
        // every range the new write skipped. A kernel build's Image, copied
        // over its predecessor by cp, booted as neither. Without the flag
        // the VFS truncates through SETATTR, which no_open never bypasses.
        let wanted = fuse::init::ASYNC_READ
            | fuse::init::BIG_WRITES
            | fuse::init::DO_READDIRPLUS
            | fuse::init::READDIRPLUS_AUTO
            | fuse::init::ASYNC_DIO
            | fuse::init::PARALLEL_DIROPS
            | fuse::init::AUTO_INVAL_DATA
            | fuse::init::MAX_PAGES
            // Without these the kernel does the "drop setuid and file
            // capabilities on write" dance itself, which costs it a GETXATTR
            // and sometimes a SETATTR per written file — one request in six of
            // a package install, producing nothing. With them, the server takes
            // on that duty, which on macOS the kernel already performs for us:
            // writing to a file clears its setuid and setgid bits, and Linux
            // file capabilities do not exist here at all. Both the old flag and
            // its replacement are offered, because which one a guest
            // understands depends on its vintage and only the newer one is
            // offered by current kernels.
            | fuse::init::HANDLE_KILLPRIV
            | fuse::init::HANDLE_KILLPRIV_V2
            | fuse::init::ABORT_ERROR;
        // Symlink targets are cached for the same duration as attributes, so
        // this is only offered when there is a watcher to withdraw it.
        let wanted = if self.policy.timings().caching() {
            wanted | fuse::init::CACHE_SYMLINKS
        } else {
            wanted
        };
        // Off, and switchable only so the decision can be re-checked — which
        // it now has been, properly, because the first attempt measured it
        // while it was breaking the ring and concluded "worth nothing" for the
        // wrong reason.
        //
        // It does exactly what it advertises. On the shape a package manager
        // writes in — one file opened once and filled by a decompressor eight
        // kilobytes at a time — it collapses eight WRITEs per file into one:
        // 12,000 requests for 1,500 files becomes 1,506.
        //
        // And it is slower anyway. The eight writes it removes cost 3.7us
        // each; the one it leaves costs 7.7, and it adds two SETATTRs per file
        // at 6.3 because the kernel has taken ownership of size and mtime and
        // has to hand them back. Measured end to end, 84us per file becomes
        // 98us, against 73 on the Mac itself.
        //
        // So there is no trade to weigh after all. It would also have moved
        // the moment a container's work becomes visible on the Mac from "as it
        // is written" to "when the file is closed", which is a promise rather
        // than a tuning knob — but that argument was never needed.
        let wanted = if std::env::var("LIGHTER_FS_WRITEBACK").as_deref() == Ok("1") {
            wanted | fuse::init::WRITEBACK_CACHE
        } else {
            wanted
        };
        // The second flags word exists only behind INIT_EXT, and carries our
        // create dialect (guest patch 0004). Offered only when there is a
        // watcher, because the dialect's promise — "the server will tell you
        // when the directory changes underneath you" — is the watcher.
        let offered2 = if offered & fuse::init::INIT_EXT != 0 {
            get_u32(body, 16).unwrap_or(0)
        } else {
            0
        };
        // Off-switch for measurement: the same kernel can then be run with
        // and without the dialect, which is how its worth is established.
        let dialect = self.policy.timings().caching()
            && std::env::var("LIGHTER_FS_CREATE_DIALECT").as_deref() != Ok("0");
        let wanted = if dialect {
            wanted | fuse::init::INIT_EXT
        } else {
            wanted
        };
        let flags = wanted & offered;
        // Clone gets its own off-switch for the same reason the create
        // dialect has one: the same kernel measured with and without is the
        // only honest account of what it is worth.
        let clone = if std::env::var("LIGHTER_FS_CLONE").as_deref() == Ok("0") {
            0
        } else {
            fuse::init2::LIGHTER_CLONE
        };
        // No security or ACL attribute can exist on a Mac, so the driver
        // is told so and stops asking (guest patch 0006). `LIGHTER_FS_XATTR=0`
        // disclaims every attribute instead, the blunt version for measuring.
        let no_security = if self.xattrs {
            fuse::init2::LIGHTER_NO_SECURITY_XATTR
        } else {
            0
        };
        // Dentries are trusted for O_EXCL and rename targets only when the
        // guest can be told to forget one; a polled share keeps the kernel's
        // own caution.
        let trust = if self.policy.timings().caching() {
            fuse::init2::LIGHTER_TRUST_DENTRIES
        } else {
            0
        };
        let flags2 = if flags & fuse::init::INIT_EXT != 0 {
            (fuse::init2::LIGHTER_CREATE
                | fuse::init2::LIGHTER_OPEN_NOTICE
                | clone
                | no_security
                | fuse::init2::LIGHTER_NOOP_SETATTR
                | fuse::init2::LIGHTER_CALLER_OWNS
                | trust)
                & offered2
        } else {
            0
        };
        let max_write = if flags & fuse::init::MAX_PAGES != 0 {
            MAX_WRITE
        } else {
            // Without MAX_PAGES the kernel caps a request at 32 pages plus a
            // header, and asking for more than it can send produces short
            // writes that look like a full disk.
            128 * 1024
        };
        self.max_write.store(max_write, Ordering::Relaxed);
        tracing::info!(
            guest = format_args!("{major}.{minor}"),
            max_write,
            readdirplus = flags & fuse::init::DO_READDIRPLUS != 0,
            create_dialect = flags2 & fuse::init2::LIGHTER_CREATE != 0,
            "filesystem negotiated"
        );

        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(&fuse::KERNEL_VERSION.to_le_bytes());
        out.extend_from_slice(&fuse::KERNEL_MINOR_VERSION.to_le_bytes());
        out.extend_from_slice(&max_readahead.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // max_background: kernel default
        out.extend_from_slice(&0u16.to_le_bytes()); // congestion_threshold
        out.extend_from_slice(&max_write.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // time_gran: nanoseconds
        out.extend_from_slice(&MAX_PAGES.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // map_alignment: no DAX
        out.extend_from_slice(&flags2.to_le_bytes());
        // The reserved tail. `fuse_init_out` is a fixed 64 bytes and a short
        // reply is read as garbage rather than as a short reply.
        out.resize(64, 0);
        Ok(out)
    }

    fn batch_forget(&self, body: &[u8]) {
        let Some(count) = get_u32(body, 0) else {
            return;
        };
        for index in 0..count as usize {
            let offset = 8 + index * 16;
            let (Some(nodeid), Some(nlookup)) = (get_u64(body, offset), get_u64(body, offset + 8))
            else {
                return;
            };
            self.forget(nodeid, nlookup);
        }
    }

    /// Drops a lookup reference, and with it anything held on the inode's
    /// behalf.
    ///
    /// The cached descriptor has to go with the inode: it is keyed by nodeid,
    /// and nodeids are never reused, so a survivor would be a descriptor that
    /// nothing can ever reach again.
    fn forget(&self, nodeid: u64, count: u64) {
        self.registry.forget(nodeid, count);
    }

    // --- name resolution ---------------------------------------------------

    /// Waits until `still` reports false of the inode, sleeping on the apply
    /// queue's completions between looks.
    ///
    /// The loop, rather than a single wait, closes a real gap: an overlay
    /// flag is raised before its job is pushed, so a barrier can see the
    /// flag while the queue is still empty. The flag only falls when the job
    /// applies, so looping on the flag is both correct and terminating; the
    /// wait inside costs the inode's own job rather than the whole queue's
    /// backlog.
    fn settle_while(&self, inode: &Inode, still: impl Fn(&Inode) -> bool) {
        if !still(inode) {
            return;
        }
        // Whatever is waited for must be on the queue to be waited for: a
        // held-back create, of this file or of the names in this directory.
        if inode.is_dir {
            self.materialize_children(inode);
        } else {
            self.materialize_why(inode.id(), 0);
        }
        let mut idle_since: Option<std::time::Instant> = None;
        while still(inode) {
            self.apply.wait_while(|| still(inode));
            if !still(inode) {
                break;
            }
            // A flag still up with nothing queued, for longer than any
            // acknowledgement takes to push its job, is a flag nothing will
            // ever lower: the host has applied everything, so the host is
            // the truth and waiting is a hang. Say so, loudly, and answer
            // from the host. Wall time, not spins: an acknowledgement raises
            // its flag before it pushes, and under a burst another worker
            // can arrive in that gap — a thousand yields was measured
            // giving up inside it, and answering ESTALE for a file whose
            // create was a microsecond from the queue.
            if self.apply.depth() == 0 {
                let since = *idle_since.get_or_insert_with(std::time::Instant::now);
                if since.elapsed() > std::time::Duration::from_millis(200) {
                    tracing::error!(
                        dev = inode.dev(),
                        ino = inode.ino(),
                        pending = inode.is_pending(),
                        dirty = inode.is_dirty(),
                        meta_shadowed = inode.meta_shadowed(),
                        listing_shadowed = inode.listing_shadowed(),
                        "a settle flag is up with an empty queue; answering from the host"
                    );
                    break;
                }
            } else {
                idle_since = None;
            }
            std::thread::yield_now();
        }
    }

    /// Queues the create a nodeid was promised with, if it has not been.
    ///
    /// A create is acknowledged as a promise and its job held back until
    /// something needs the file — a write, a rename, a link, a barrier — or
    /// the guest releases the handle. pnpm opens every file it imports and
    /// then clones over it: queued at once, the create had run before the
    /// clone arrived, and every import paid a create, an unlink and a clone.
    /// Held back, the clone withdraws it and pays for the clone alone.
    fn materialize_why(&self, nodeid: u64, why: usize) {
        if materialize_held(
            &self.deferred,
            &self.apply,
            &self.registry,
            &self.open_cache,
            self.park_creates,
            nodeid,
        ) {
            MATERIALIZE_N[why].fetch_add(1, Ordering::Relaxed);
        }
    }

    fn materialize_children(&self, dir: &Inode) {
        for (_, nodeid) in dir.pending_children_snapshot() {
            self.materialize_why(nodeid, 1);
        }
    }

    fn materialize_all(&self) {
        let all: Vec<u64> = self
            .deferred
            .map
            .lock()
            .expect("held creates poisoned")
            .keys()
            .copied()
            .collect();
        for nodeid in all {
            self.materialize_why(nodeid, 2);
        }
    }

    /// Withdraws a held-back create: the file it promised is never made.
    /// `true` if it was still held.
    fn withdraw(&self, nodeid: u64) -> bool {
        let held = self
            .deferred
            .map
            .lock()
            .expect("held creates poisoned")
            .remove(&nodeid);
        match held {
            Some(held) => {
                self.deferred.bytes.fetch_sub(held.bytes, Ordering::Relaxed);
                // Writes acknowledged into a file that will never exist:
                // their promise ends with it.
                if let Some(inode) = self.registry.get(nodeid) {
                    for _ in &held.writes {
                        inode.write_applied(Ok(()));
                    }
                }
                true
            }
            None => false,
        }
    }

    fn inode(&self, nodeid: u64) -> Result<std::sync::Arc<Inode>, i32> {
        self.registry.get(nodeid).ok_or(linux::ENOENT)
    }

    /// The nodeid a request should be served under.
    ///
    /// A clone replaced a file under the guest's open descriptor; the
    /// descriptor still names the old nodeid, and everything keyed by nodeid
    /// — the inode, its cached descriptors, its overlays — belongs to the
    /// replacement. Resolved once, at dispatch, so no handler can see the
    /// old one. Bounded, since a replacement can itself be replaced.
    fn resolve(&self, nodeid: u64) -> u64 {
        let mut id = nodeid;
        for _ in 0..8 {
            match self.registry.get(id).and_then(|inode| inode.forwarded()) {
                Some(next) => id = next,
                None => break,
            }
        }
        id
    }

    fn directory(&self, nodeid: u64) -> Result<std::sync::Arc<Inode>, i32> {
        let inode = self.inode(nodeid)?;
        if !inode.is_dir {
            return Err(linux::ENOTDIR);
        }
        Ok(inode)
    }

    /// The live host path of an inode, as a C string.
    fn path(&self, inode: &Inode) -> Result<CString, i32> {
        // Path-based operations (access, xattr, link, setattr) need a file
        // that exists; settle it once, here, for all of them.
        self.settle_while(inode, |inode| inode.is_pending());
        // A file without a descriptor of its own is found by its parent and
        // its name, and what the name resolves to is checked against the
        // inode's own identity, since the Mac may have moved it since. Then
        // it is named by that identity where the volume serves one, not as
        // the parent's identity path and the name: macOS 26 resolves
        // `/.vol/<dev>/<dir>/<name>` through the directory's whole path, so a
        // file more than 1,024 bytes deep was ENAMETOOLONG to every xattr,
        // and a chown failed (pjdfstest chown/03 on the M1; macOS 27 does
        // not). Where it serves none, the parent's path and the name.
        if let Ok(Located::At(parent, name)) = inode.locate()
            && let Ok(st) = sys::stat_at(parent.raw_fd(), &name)
            && st.st_ino == inode.ino()
            && st.st_dev as i64 == inode.dev()
        {
            if let Some(identity) = self.volfs.identity(parent.raw_fd(), inode.dev(), st.st_ino) {
                return sys::c_path(&identity);
            }
            let base = self.volfs.path_of(parent.raw_fd())?;
            return sys::c_path(&base.join(std::ffi::OsStr::from_bytes(name.to_bytes())));
        }
        let fd = match inode.reference() {
            Ok(fd) => fd,
            Err(errno) => {
                if self.stats.enabled() {
                    tracing::warn!(
                        errno,
                        pending = inode.is_pending(),
                        cancelled = inode.is_cancelled(),
                        forwarded = inode.forwarded().is_some(),
                        dirty = inode.is_dirty(),
                        dev = inode.dev(),
                        ino = inode.ino(),
                        "path(): no descriptor"
                    );
                }
                return Err(errno);
            }
        };
        sys::c_path(&self.volfs.path_of(fd.raw_fd())?)
    }

    /// Looks a name up under `parent` and registers it, producing the reply
    /// body that LOOKUP, CREATE, MKDIR and friends all end with.
    fn entry(&self, parent: &Arc<Inode>, name: &CString) -> Result<EntryOut, i32> {
        let mark = self.apply.applied();
        let st = parent.under_name(name, sys::stat_at)?;
        self.entry_from(parent, name, st, mark)
    }

    /// [`Server::entry`], for a caller that already has the `stat`.
    /// `mark` is the queue's applied count from before `st` was taken; see
    /// the overlay step in [`Server::entry_with_reference`].
    fn entry_from(
        &self,
        parent: &Arc<Inode>,
        name: &CString,
        st: libc::stat,
        mark: u64,
    ) -> Result<EntryOut, i32> {
        // A name promised to a pending inode is that inode, whatever the host
        // says. The host can say plenty: an asynchronous mkdir's job has made
        // the directory before it has claimed the identity, and a listing of
        // the parent in that window — readdirplus stats every entry — found
        // the numbers unclaimed and registered a second inode for them. The
        // guest went on using the first; the server resolved the second; a
        // removal promised on one was invisible to the other, and `rm -rf`
        // failed ENOTEMPTY on an M1 in every run.
        if let Some(nodeid) = parent.pending_child(name.to_bytes())
            && let Some(inode) = self.registry.get(nodeid)
            && let Some(entry) = self.answer_promise(parent, &inode, nodeid)?
        {
            return Ok(entry);
        }
        let entry = self.entry_with_reference(parent, st, mark, || {
            let is_symlink = st.st_mode as u32 & libc::S_IFMT as u32 == libc::S_IFLNK as u32;
            // A regular file the guest names into a full share, or on a
            // network volume, is registered parked, with no descriptor at
            // all: it is operated on through this parent's descriptor from
            // here on (`Inode::locate`), and opening one only to have the
            // sweep close it again was an `open` and a `close` per file of a
            // package tree. On a network volume it was a handle on the
            // server, held until the guest forgot the file (#93).
            if !is_symlink
                && st.st_mode as u32 & libc::S_IFMT as u32 == libc::S_IFREG as u32
                && self.registry.parks_new(st.st_dev as i64, false)
            {
                return Err(PARK_ON_ENTRY);
            }
            parent.under_name(name, |dir, at| sys::open_reference(dir, at, is_symlink))
        });
        let entry = match entry {
            Err(PARK_ON_ENTRY) => {
                // Registered here and counted once, below: the reply names it
                // once, so the guest forgets it once.
                let (dev, ino) = (st.st_dev as i64, st.st_ino);
                let inode = match self.registry.identified(dev, ino, birth(&st)) {
                    Some(existing) => Some(existing),
                    None => {
                        let id = self.registry.insert_parked(
                            dev,
                            ino,
                            (st.st_birthtime, st.st_birthtime_nsec),
                        );
                        self.registry.get(id)
                    }
                };
                if let Some(inode) = inode {
                    inode.set_place(parent, name);
                }
                return self.entry_with_reference(parent, st, mark, || Err(linux::EIO));
            }
            other => other?,
        };
        if let Some(inode) = self.registry.get(entry.nodeid) {
            inode.set_place(parent, name);
        }
        Ok(entry)
    }

    /// The common tail of every reply that names an inode.
    ///
    /// `reference` is only called when the inode is new to us, which is the
    /// whole reason it is a closure: on the hot path — a name the guest has
    /// looked up before — no descriptor is opened at all.
    fn entry_with_reference(
        &self,
        parent: &Inode,
        st: libc::stat,
        mark: u64,
        reference: impl FnOnce() -> Result<std::os::fd::OwnedFd, i32>,
    ) -> Result<EntryOut, i32> {
        let mode = st.st_mode as u32;
        let is_dir = mode & libc::S_IFMT as u32 == libc::S_IFDIR as u32;
        let is_symlink = mode & libc::S_IFMT as u32 == libc::S_IFLNK as u32;
        let (dev, ino) = (st.st_dev as i64, st.st_ino);

        // An inode we already hold needs no second descriptor. Worth the extra
        // branch: this is the single hottest path in the whole server, and the
        // descriptor it skips opening is most of the cost of a repeated lookup.
        let nodeid = match self.registry.relookup(dev, ino, birth(&st)) {
            Some(existing) => existing,
            None => self
                .registry
                .insert(reference()?, dev, ino, is_dir, is_symlink, birth(&st)),
        };

        // Validity is asked of the *parent*, because that is what the host
        // would have had to change for this name to mean something else.
        let answer = if is_dir {
            Answer::Directory
        } else {
            Answer::File
        };
        let entry_valid = self.policy.validity(parent.dev(), parent.ino(), answer);
        let attr_valid = self.policy.attr_validity(dev, ino);
        let mut attr = self.attr(&st);
        // While writes or setattrs for this file sit on the apply queue, the
        // host stat lags what the guest was promised; the overlay is the truth.
        //
        // The inode was not known until the stat named it, so the promise
        // could not be read first (`attr_of`). If it is empty now but a job
        // for this file was outstanding at `mark`, that job may have applied
        // while the stat was in flight and the stat be of the moment before:
        // the file is stat'd again, with nothing left to race.
        if !is_dir && let Some(inode) = self.registry.get(nodeid) {
            // The stat above was made before the inode was known, so not
            // under its link gate (`attr_of`): with a link outstanding, made
            // again under it.
            let gate = inode.link_gate();
            if inode.extra_links() > 0 {
                attr = self.attr(&self.stat_inode(nodeid, &inode)?);
            }
            let overlay = inode.overlay();
            drop(gate);
            if !overlay.is_empty() {
                self.overlay_attr(&overlay, &mut attr);
            } else if inode.settle_seq() > mark {
                attr = self.attr(&self.stat_inode(nodeid, &inode)?);
            }
        }
        if self.ownership.load(Ordering::Relaxed)
            && let Some(inode) = self.registry.get(nodeid)
        {
            self.own(&inode, Some(parent), &mut attr);
        }
        Ok(EntryOut {
            nodeid,
            generation: 0,
            entry_valid: entry_valid.as_secs(),
            attr_valid: attr_valid.as_secs(),
            entry_valid_nsec: entry_valid.subsec_nanos(),
            attr_valid_nsec: attr_valid.subsec_nanos(),
            attr,
        })
    }

    /// The reply that says "this name does not exist, and you may remember
    /// that for a while".
    ///
    /// Module resolution is mostly failed lookups — `require('x')` stats a
    /// dozen paths that are not there for every one that is — so caching the
    /// absence is worth as much as caching the presence. A `nodeid` of zero is
    /// how the protocol spells it; with no validity it is just ENOENT, which
    /// is what an unwatched share falls back to.
    fn missing(&self, parent: &Inode, name: &std::ffi::CStr) -> Result<Vec<u8>, i32> {
        if self.stats.enabled() {
            static SAMPLED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SAMPLED.fetch_add(1, Ordering::Relaxed).is_multiple_of(4000) {
                tracing::warn!(parent = ?self.path(parent).ok(), name = ?name, "ENOENT-SAMPLE");
            }
        }
        let valid = self
            .policy
            .validity(parent.dev(), parent.ino(), Answer::Missing);
        if valid.is_zero() {
            return Err(linux::ENOENT);
        }
        let mut out = Vec::with_capacity(fuse::ENTRY_OUT_LEN);
        EntryOut {
            nodeid: 0,
            generation: 0,
            entry_valid: valid.as_secs(),
            attr_valid: 0,
            entry_valid_nsec: valid.subsec_nanos(),
            attr_valid_nsec: 0,
            attr: Attr::default(),
        }
        .encode(&mut out);
        Ok(out)
    }

    fn checked_name(&self, raw: &[u8]) -> Result<CString, i32> {
        if raw.len() > NAME_MAX {
            return Err(linux::ENAMETOOLONG);
        }
        sys::safe_name(raw)
    }

    // --- identity ----------------------------------------------------------

    /// Host uid to the one the guest should see.
    fn to_guest_uid(&self, uid: u32) -> u32 {
        if uid == self.host_uid { 0 } else { uid }
    }

    fn to_guest_gid(&self, gid: u32) -> u32 {
        if gid == self.host_gid { 0 } else { gid }
    }

    /// The owner a container recorded for this inode, if any
    /// ([`crate::ownership`]). One atomic load on a share with no records,
    /// and no read for a file whose directory has no owned entries.
    ///
    /// `parent` is the directory the inode was just reached through, where
    /// the caller has it: a first lookup replies before the inode's place is
    /// set. Otherwise the place is used, and with neither the record is read.
    fn recorded_owner(&self, inode: &Inode, parent: Option<&Inode>) -> Option<(u32, u32)> {
        self.record_of(inode, parent).recorded()
    }

    /// The inode's record, read if it may have one ([`Self::recorded_owner`]).
    fn record_of(&self, inode: &Inode, parent: Option<&Inode>) -> crate::ownership::Owner {
        use crate::ownership::Owner;
        if !self.ownership.load(Ordering::Relaxed) {
            return Owner::Mac;
        }
        match inode.owner() {
            // A pending inode has no host file to read yet, and no record:
            // a create records no owner, only a chown does.
            Owner::Unknown if inode.is_pending() => Owner::Mac,
            Owner::Unknown => {
                let unmarked = match parent {
                    Some(parent) => !self.may_hold_owned(parent),
                    None => inode
                        .place()
                        .is_some_and(|(parent, _)| !self.may_hold_owned(&parent)),
                };
                let owner = if unmarked {
                    Owner::Mac
                } else {
                    match self.read_owner(inode) {
                        Some(owner) => owner,
                        None => return Owner::Mac,
                    }
                };
                inode.set_owner(owner);
                owner
            }
            known => known,
        }
    }

    /// The permission bits the guest sees: the record's where it holds them
    /// ([`Self::recorded_mode`]), else the file's.
    fn permissions_of(&self, inode: &Inode) -> Result<u32, i32> {
        if let Some(mode) = self.recorded_mode(inode, self.record_of(inode, None)) {
            return Ok(mode);
        }
        Ok(self.stat_of(inode)?.st_mode as u32 & 0o7777)
    }

    /// The bits a record holds in place of the file's own: any it has on a
    /// volume that keeps none, and those it keeps ([`Modes`]) on a network
    /// share or where the host file could not have them ([`lifted`]).
    /// Otherwise the file's are the truth, a chmod being one the file takes.
    fn recorded_mode(&self, inode: &Inode, record: crate::ownership::Owner) -> Option<u32> {
        if !self.volumes.keeps_permissions(inode.dev()) {
            record.mode()
        } else {
            record.kept_mode()
        }
    }

    /// Whether anything directly inside a directory may have a record: its
    /// [`crate::ownership::MARKER`], read once. Unreadable reads as marked,
    /// so a directory that cannot be asked costs a read rather than an owner.
    fn may_hold_owned(&self, dir: &Inode) -> bool {
        use crate::ownership::{MARKER, Mark};
        match dir.mark() {
            Mark::Marked => return true,
            Mark::Unmarked => return false,
            Mark::Unknown => {}
        }
        if dir.is_pending() {
            // Made by a root caller and not on the host yet: nothing in it
            // has been given an owner (that takes a synchronous create).
            return false;
        }
        let Ok(path) = self.path(dir) else {
            return true;
        };
        let mark = match sys::get_xattr(&path, MARKER, &mut []) {
            Ok(_) => Mark::Marked,
            Err(errno) if errno == linux::ENODATA => Mark::Unmarked,
            Err(_) => return true,
        };
        dir.set_mark(mark);
        mark == Mark::Marked
    }

    /// Marks `to` when `from` is marked ([`crate::ownership::MARKER`]): a
    /// file with a record that moves there must still be looked for there.
    /// A container's chown, a kept mode, a socket: each read as the Mac
    /// user's plain file once moved into a directory nothing marked, and
    /// stayed that way. A rename out of a directory nothing in which has a
    /// record, which is every rename a package install makes, costs nothing.
    fn carry_mark(&self, from: &Inode, to: &Inode) {
        use crate::ownership::{MARKER, Mark};
        if from.id() == to.id()
            || to.mark() == Mark::Marked
            || !self.ownership.load(Ordering::Relaxed)
            || !self.may_hold_owned(from)
        {
            return;
        }
        let Ok(path) = self.path(to) else {
            return;
        };
        if with_owner_write(&path, || sys::set_xattr(&path, MARKER, b"1", 0)).is_ok() {
            to.set_mark(Mark::Marked);
        }
    }

    /// `None` if the file cannot be reached right now, which is not the
    /// same as having no record and so is not remembered.
    fn read_owner(&self, inode: &Inode) -> Option<crate::ownership::Owner> {
        use crate::ownership::{Owner, RECORD, parse};
        let path = self.path(inode).ok()?;
        let mut record = [0u8; 128];
        Some(match sys::get_xattr(&path, RECORD, &mut record) {
            Ok(len) => parse(&record[..len]).unwrap_or(Owner::Mac),
            Err(errno) if errno == linux::ENODATA || errno == linux::ERANGE => Owner::Mac,
            Err(_) => return None,
        })
    }

    /// A recorded owner laid over what the host stat says.
    fn own(&self, inode: &Inode, parent: Option<&Inode>, attr: &mut Attr) {
        let record = self.record_of(inode, parent);
        if let Some((uid, gid)) = record.recorded() {
            attr.uid = uid;
            attr.gid = gid;
            attr.flags = 0;
        }
        if let Some(mode) = self.recorded_mode(inode, record) {
            attr.mode = (attr.mode & !0o7777) | mode;
        }
        if let Some(special) = record.special() {
            attr.mode = special.kind | (attr.mode & 0o7777);
            attr.rdev = special.rdev;
            attr.size = 0;
        }
    }

    /// Records a container's owner and the file's permission bits, or clears
    /// the record when the owner is root again, which the Mac user already
    /// appears as — except on a volume that keeps no permissions, where the
    /// record is the only place the bits are kept. The file's directory is
    /// marked, so that the record is looked for.
    fn record_owner(
        &self,
        inode: &Inode,
        parent: Option<&Inode>,
        path: &CStr,
        (uid, gid): (u32, u32),
        mode: u32,
    ) -> Result<(), i32> {
        use crate::ownership::{MARKER, Mark, Owner, RECORD, encode};
        let special = inode.owner().special();
        // A special file is a regular file on the Mac: its record is what it
        // is, and its bits are the record's.
        let kept =
            self.volumes.network(inode.dev()) || lifted(mode, inode.is_dir) || special.is_some();
        if (uid, gid) == (0, 0) && self.volumes.keeps_permissions(inode.dev()) && !kept {
            match with_owner_write(path, || sys::remove_xattr(path, RECORD)) {
                Err(errno) if errno != linux::ENODATA => return Err(errno),
                _ => {}
            }
            inode.set_owner(Owner::Mac);
            return Ok(());
        }
        self.modes.mark_root();
        let place = if parent.is_none() {
            inode.place()
        } else {
            None
        };
        let parent = parent.or(place.as_ref().map(|(parent, _)| &**parent));
        if let Some(parent) = parent
            && parent.mark() != Mark::Marked
        {
            // Before the record: a record in an unmarked directory would be
            // one nothing reads after a restart.
            let parent_path = self.path(parent)?;
            with_owner_write(&parent_path, || {
                sys::set_xattr(&parent_path, MARKER, b"1", 0)
            })?;
            parent.set_mark(Mark::Marked);
        }
        let record = encode(uid, gid, mode, kept, special);
        with_owner_write(path, || {
            set_ours(
                || sys::set_xattr(path, RECORD, &record, 0),
                || sys::remove_xattr(path, RECORD),
            )
        })?;
        inode.set_owner(Owner::Set {
            uid,
            gid,
            mode: Some(mode & 0o7777),
            kept,
            special,
        });
        Ok(())
    }

    /// Keeps the bits a file was just made with ([`Modes`]) on a network
    /// share, whose server may have given it bits of its own, and where the
    /// host file could not have them ([`lifted`]); and answers with them.
    fn keep_made(&self, parent: &Inode, entry: &mut EntryOut, mode: u32) {
        let is_dir = entry.attr.mode & libc::S_IFMT as u32 == libc::S_IFDIR as u32;
        if !self.volumes.network(parent.dev()) && !lifted(mode, is_dir) {
            return;
        }
        let Some(inode) = self.registry.get(entry.nodeid) else {
            return;
        };
        let Ok(fd) = inode.reference() else {
            return;
        };
        self.modes.keep(&inode, Some(parent), fd.raw_fd(), mode);
        if let Some(mode) = inode.owner().kept_mode() {
            entry.attr.mode = (entry.attr.mode & !0o7777) | mode;
        }
    }

    /// The owner a SETATTR asks for, in the guest's numbering: each half the
    /// request leaves out stays as it is.
    fn requested_owner(
        &self,
        valid: u32,
        body: &[u8],
        (uid, gid): (u32, u32),
    ) -> Result<(u32, u32), i32> {
        Ok((
            if valid & fuse::fattr::UID != 0 {
                get_u32(body, 76).ok_or(linux::EINVAL)?
            } else {
                uid
            },
            if valid & fuse::fattr::GID != 0 {
                get_u32(body, 80).ok_or(linux::EINVAL)?
            } else {
                gid
            },
        ))
    }

    fn attr(&self, st: &libc::stat) -> Attr {
        // Inode numbers must be unique across the whole share, and a share can
        // span mount points — a `~/src` with a case-sensitive disk image
        // mounted inside it is ordinary on a Mac. Numbers from the root device
        // pass through so that hard links and `find -samefile` behave; anything
        // else is mixed with its device so two filesystems cannot collide.
        let ino = if st.st_dev as i64 == self.root_dev {
            st.st_ino
        } else {
            mix(st.st_dev as u64, st.st_ino)
        };
        Attr {
            ino,
            size: st.st_size as u64,
            blocks: st.st_blocks as u64,
            atime: st.st_atime,
            mtime: st.st_mtime,
            ctime: st.st_ctime,
            atimensec: st.st_atime_nsec as u32,
            mtimensec: st.st_mtime_nsec as u32,
            ctimensec: st.st_ctime_nsec as u32,
            mode: st.st_mode as u32,
            nlink: st.st_nlink as u32,
            uid: self.to_guest_uid(st.st_uid),
            gid: self.to_guest_gid(st.st_gid),
            rdev: st.st_rdev as u32,
            blksize: st.st_blksize as u32,
            flags: if st.st_uid == self.host_uid {
                fuse::attr::LIGHTER_CALLER_UID
            } else {
                0
            } | if st.st_gid == self.host_gid {
                fuse::attr::LIGHTER_CALLER_GID
            } else {
                0
            },
        }
    }

    fn attr_reply(&self, st: &libc::stat) -> Vec<u8> {
        let valid = self.policy.attr_validity(st.st_dev as i64, st.st_ino);
        let mut out = Vec::with_capacity(fuse::ATTR_LEN + 16);
        out.extend_from_slice(&valid.as_secs().to_le_bytes());
        out.extend_from_slice(&valid.subsec_nanos().to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // padding
        self.attr(st).encode(&mut out);
        out
    }

    fn entry_reply(&self, entry: &EntryOut) -> Vec<u8> {
        let mut out = Vec::with_capacity(fuse::ENTRY_OUT_LEN);
        entry.encode(&mut out);
        out
    }

    // --- operations --------------------------------------------------------

    fn lookup(&self, parent: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let parent = self.directory(parent)?;
        let (name, _) = get_name(body).ok_or(linux::EINVAL)?;
        let name = self.checked_name(name)?;
        // A name promised to a pending create resolves to its pending inode:
        // the host directory does not know it yet, and ENOENT — worse, a
        // cached ENOENT — would be a lie.
        if self.debug_name.as_deref() == Some(name.to_bytes()) {
            tracing::warn!(
                parent = parent.id(),
                pending_child = ?parent.pending_child(name.to_bytes()),
                gone = parent.name_pending_gone(name.to_bytes()),
                parent_pending = parent.is_pending(),
                host = ?parent.reference().ok().map(|r| sys::stat_at(r.raw_fd(), &name).map(|st| st.st_ino)),
                queued = self.apply.depth(),
                "NAME-DEBUG lookup"
            );
        }
        // Released as its promise was kept, it is the host's to answer for.
        if let Some(nodeid) = parent.pending_child(name.to_bytes())
            && let Some(inode) = self.registry.get(nodeid)
            && let Some(entry) = self.answer_promise(&parent, &inode, nodeid)?
        {
            return Ok(self.entry_reply(&entry));
        }
        if parent.name_pending_gone(name.to_bytes()) {
            // The host still lists it; the guest was promised it is gone.
            if self.debug_enoent {
                tracing::warn!(
                    parent = parent.id(),
                    name = %name.to_string_lossy(),
                    promised = ?parent.pending_children_snapshot().iter().map(|(n, id)| format!("{}#{id}", String::from_utf8_lossy(n))).collect::<Vec<_>>(),
                    gone = ?parent.pending_gone_snapshot().iter().map(|n| String::from_utf8_lossy(n).into_owned()).collect::<Vec<_>>(),
                    queued = self.apply.depth(),
                    "ENOENT-DEBUG lookup of a name promised gone"
                );
            }
            return self.missing(&parent, &name);
        }
        if parent.is_pending() {
            // A directory that is still a promise holds only promises.
            return self.missing(&parent, &name);
        }
        let looked = self.entry(&parent, &name);
        if self.stats.enabled() {
            self.stats.count(match &looked {
                Ok(_) => "lookup=found",
                Err(errno) if *errno == linux::ENOENT => "lookup=enoent",
                Err(_) => "lookup=error",
            });
        }
        match looked {
            Ok(entry) => Ok(self.entry_reply(&entry)),
            Err(linux::ENOENT) => {
                if self.debug_enoent {
                    let held = sys::path_of(parent.reference()?.raw_fd())
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|e| format!("<no path: {e}>"));
                    tracing::warn!(
                        parent_dev = parent.dev(),
                        parent_ino = parent.ino(),
                        held,
                        name = %name.to_string_lossy(),
                        "ENOENT-DEBUG lookup miss"
                    );
                }
                self.missing(&parent, &name)
            }
            Err(other) => Err(other),
        }
    }

    fn getattr(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        if self.stats.enabled() {
            // Which inodes a workload stats: a pending promise, a directory,
            // a file it wrote, or a file — and whether by handle. What made
            // pnpm's sixty thousand stats a run visible as new inodes whose
            // first stat the guest would not answer itself.
            let flags = get_u32(body, 0).unwrap_or(0);
            let kind = match self.inode(nodeid) {
                Ok(inode) if inode.is_pending() => "pending",
                Ok(inode) if inode.is_dir => "dir",
                Ok(inode) if inode.is_dirty() => "dirty-file",
                Ok(_) => "file",
                Err(_) => "unknown",
            };
            self.stats.count(&format!(
                "getattr={kind}{}",
                if flags & fuse::GETATTR_FH != 0 {
                    "+fh"
                } else {
                    ""
                }
            ));
        }
        if let Ok(inode) = self.inode(nodeid)
            && inode.is_pending()
        {
            // No host file to stat yet; the promise is the truth.
            let entry = self.pending_entry(&inode, &inode, nodeid);
            let valid = self.policy.attr_validity(inode.dev(), inode.ino());
            let mut out = Vec::with_capacity(fuse::ATTR_LEN + 16);
            out.extend_from_slice(&valid.as_secs().to_le_bytes());
            out.extend_from_slice(&valid.subsec_nanos().to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // padding
            entry.attr.encode(&mut out);
            return Ok(out);
        }
        let inode = self.inode(nodeid).ok();
        if let Some(inode) = &inode {
            // A queued unlink will change this inode's link count; a stat
            // now would answer with the past.
            self.settle_while(inode, |inode| inode.meta_shadowed());
        }
        // The promise before the stat: `attr_of` says why.
        let overlay = inode
            .as_ref()
            .map(|inode| inode.overlay())
            .unwrap_or_default();
        let st = {
            let inode = self.inode(nodeid)?;
            self.stat_inode(nodeid, &inode)?
        };
        let mut out = self.attr_reply(&st);
        let owned = self.ownership.load(Ordering::Relaxed);
        if !overlay.is_empty() || owned {
            let mut attr = self.attr(&st);
            self.overlay_attr(&overlay, &mut attr);
            if let Some(inode) = &inode {
                self.own(inode, None, &mut attr);
            }
            out.truncate(16);
            attr.encode(&mut out);
        }
        Ok(out)
    }

    /// Requests for nothing, answered before they cost anything.
    ///
    /// Two shapes a package install sends by the hundred thousand. Every
    /// `open(O_TRUNC)` on a file the guest has just created arrives as a
    /// truncate to zero (ATOMIC_O_TRUNC is deliberately off), against a file
    /// that is still a pending, empty promise. And a chown to root, which
    /// after the identity map is the ownership the file already has. Both
    /// used to settle the file's queued create and revive it by path first,
    /// then discover there was nothing to do.
    fn setattr_noop(
        &self,
        inode: &std::sync::Arc<Inode>,
        nodeid: u64,
        valid: u32,
        body: &[u8],
    ) -> Result<Option<Vec<u8>>, i32> {
        const OWNERSHIP: u32 = fuse::fattr::UID | fuse::fattr::GID;
        const HARMLESS: u32 = fuse::fattr::FH
            | fuse::fattr::LOCKOWNER
            | fuse::fattr::KILL_SUIDGID
            | fuse::fattr::CTIME;
        let effective = valid & !HARMLESS;
        let noop = if effective == fuse::fattr::SIZE {
            let size = get_u64(body, 16).ok_or(linux::EINVAL)?;
            // A pending file that has had nothing written is empty already.
            size == 0 && inode.is_pending() && !inode.is_dirty() && inode.overlay_size(0) == 0
        } else if effective & !OWNERSHIP == 0 && effective != 0 {
            let owner = self.recorded_owner(inode, None).unwrap_or((0, 0));
            self.requested_owner(valid, body, owner)? == owner
        } else {
            false
        };
        if !noop {
            return Ok(None);
        }
        let attr = if inode.is_pending() {
            self.pending_entry(inode, inode, nodeid).attr
        } else {
            self.attr_of(nodeid, inode)?
        };
        let valid_for = self.policy.attr_validity(inode.dev(), inode.ino());
        let mut out = Vec::with_capacity(fuse::ATTR_LEN + 16);
        out.extend_from_slice(&valid_for.as_secs().to_le_bytes());
        out.extend_from_slice(&valid_for.subsec_nanos().to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        attr.encode(&mut out);
        Ok(Some(out))
    }

    /// The asynchronous half of SETATTR: mode and times, which is what a
    /// package manager sets on every file it has just written — a quarter of
    /// a million times per pnpm install, each one having to wait for that
    /// file's queued create and writes before a synchronous chmod or utimes
    /// could even start. Queued behind them instead, in order, with the
    /// promised values laid over every read until the job lands. Ownership
    /// and size keep the synchronous path: one needs a privilege decision,
    /// the other is a truncate.
    fn setattr_pending(
        &self,
        inode: &std::sync::Arc<Inode>,
        nodeid: u64,
        valid: u32,
        body: &[u8],
    ) -> Result<Option<Vec<u8>>, i32> {
        const ASYNC_OK: u32 = fuse::fattr::MODE
            | fuse::fattr::ATIME
            | fuse::fattr::MTIME
            | fuse::fattr::ATIME_NOW
            | fuse::fattr::MTIME_NOW
            | fuse::fattr::CTIME
            | fuse::fattr::FH
            | fuse::fattr::LOCKOWNER
            | fuse::fattr::KILL_SUIDGID;
        if !self.apply.accepting()
            || valid & !ASYNC_OK != 0
            || valid
                & (fuse::fattr::MODE
                    | fuse::fattr::ATIME
                    | fuse::fattr::MTIME
                    | fuse::fattr::ATIME_NOW
                    | fuse::fattr::MTIME_NOW)
                == 0
            || inode.is_dir
            || inode.is_symlink
            // Kept in the record, which needs the file.
            || (valid & fuse::fattr::MODE != 0
                && (!self.volumes.keeps_permissions(inode.dev())
                    || get_u32(body, 68).is_some_and(|mode| lifted(mode, inode.is_dir))
                    || self.record_of(inode, None).kept_mode().is_some()))
        {
            return Ok(None);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let now = (now.as_secs() as i64, now.subsec_nanos() as i64);
        let time = |set: u32, set_now: u32, sec: usize, nsec: usize| {
            if valid & set_now != 0 {
                Some(now)
            } else if valid & set != 0 {
                match (get_u64(body, sec), get_u32(body, nsec)) {
                    (Some(s), Some(ns)) => Some((s as i64, ns as i64)),
                    _ => None,
                }
            } else {
                None
            }
        };
        let mut change = crate::inode::AttrOverride {
            mode: (valid & fuse::fattr::MODE != 0).then(|| get_u32(body, 68).unwrap_or(0) & 0o7777),
            atime: time(fuse::fattr::ATIME, fuse::fattr::ATIME_NOW, 32, 56),
            mtime: time(fuse::fattr::MTIME, fuse::fattr::MTIME_NOW, 40, 60),
            landed: false,
        };
        // A chmod to the mode the file already has is a request for nothing,
        // and a package manager makes a great many of them; the syscall it
        // would queue is fifteen microseconds of APFS the drainer can spend
        // on something that changes a file.
        if change.mode.is_some() {
            let current_mode = if let Some(meta) = inode.pending_meta() {
                Some(meta.mode & 0o7777)
            } else {
                inode
                    .attr_override()
                    .and_then(|over| over.mode)
                    .or_else(|| self.permissions_of(inode).ok())
            };
            if change.mode == current_mode {
                change.mode = None;
            }
        }
        if change.mode.is_none() && change.atime.is_none() && change.mtime.is_none() {
            // Nothing to do; answer with what the file already is — which,
            // for a file still pending, is what it was promised. (A stat
            // here was the ESTALE that turned every pnpm import into a
            // hardlink: libuv's copyfile chmods the destination it has just
            // created, to the mode it already has.)
            let attr = if inode.is_pending() {
                let mut attr = self.pending_entry(inode, inode, nodeid).attr;
                self.overlay_attr(&inode.overlay(), &mut attr);
                attr
            } else {
                self.attr_of(nodeid, inode)?
            };
            let valid_for = self.policy.attr_validity(inode.dev(), inode.ino());
            let mut out = Vec::with_capacity(fuse::ATTR_LEN + 16);
            out.extend_from_slice(&valid_for.as_secs().to_le_bytes());
            out.extend_from_slice(&valid_for.subsec_nanos().to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            attr.encode(&mut out);
            return Ok(Some(out));
        }
        // A create still held back takes the change into its promise and
        // its job applies it: no second job and — the point — nothing that
        // forces the create early. libuv chmods every file it copies into
        // before it clones over it, and that chmod was making the file it
        // was about to replace. Under the same lock the job is taken with,
        // so a change cannot fall between the job reading its promise and
        // keeping it.
        let kept_by_create = {
            let held = self.deferred.map.lock().expect("held creates poisoned");
            if held.contains_key(&nodeid) {
                inode.attr_acked(change);
                inode.attr_merged();
                true
            } else {
                false
            }
        };
        if !kept_by_create {
            inode.attr_acked(change);
        }
        // Four setattrs per file is what pnpm sends; one job per file is
        // what APFS should hear. A job still waiting takes the merge, unless
        // a write has been queued since it was opened.
        if kept_by_create {
            // Already kept.
        } else if !inode.merge_attr(change) {
            self.materialize_why(nodeid, 4);
            let batch = std::sync::Arc::new(std::sync::Mutex::new(change));
            // Opened before the push: `Inode::open_attr_batch` says why.
            inode.open_attr_batch(batch.clone());
            let job = {
                let inode = inode.clone();
                let open_cache = self.open_cache.clone();
                let batch = batch.clone();
                let keep = self
                    .volumes
                    .network(inode.dev())
                    .then(|| self.modes.clone());
                move || {
                    let change = inode
                        .take_attr_batch(&batch)
                        .unwrap_or_else(|| *batch.lock().expect("attr batch poisoned"));
                    let result = (|| {
                        if change.landed {
                            return Ok(());
                        }
                        let cached = open_cache.file(nodeid, false);
                        let via = match &cached {
                            Some(file) => Via::Raw(file.fd.as_raw_fd()),
                            None => via(&inode)?,
                        };
                        if let Some(mode) = change.mode {
                            let changed = match &via {
                                Via::Raw(raw) => sys::chmod_fd(*raw, mode),
                                Via::Fd(fd) => sys::chmod_fd(fd.raw_fd(), mode),
                                Via::At(parent, name) => sys::chmod_at(parent.raw_fd(), name, mode),
                            };
                            match changed {
                                Ok(()) => {}
                                Err(errno) if keep.is_some() && refused(errno) => {}
                                Err(errno) => return Err(errno),
                            }
                            if let Some(modes) = &keep {
                                match &via {
                                    Via::Raw(raw) => modes.keep(&inode, None, *raw, mode),
                                    Via::Fd(fd) => modes.keep(&inode, None, fd.raw_fd(), mode),
                                    Via::At(parent, name) => {
                                        let file =
                                            sys::open_reference(parent.raw_fd(), name, false)?;
                                        modes.keep(&inode, None, file.as_raw_fd(), mode);
                                    }
                                }
                            }
                        }
                        if change.atime.is_some() || change.mtime.is_some() {
                            let at = |t: Option<(i64, i64)>| match t {
                                Some((s, ns)) => TimeSpec::At(s, ns as u32),
                                None => TimeSpec::Omit,
                            };
                            let (atime, mtime) = (at(change.atime), at(change.mtime));
                            match &via {
                                Via::Raw(raw) => sys::utimes_fd(*raw, atime, mtime)?,
                                Via::Fd(fd) => sys::utimes_fd(fd.raw_fd(), atime, mtime)?,
                                Via::At(parent, name) => {
                                    sys::utimes_at(parent.raw_fd(), name, atime, mtime)?
                                }
                            }
                            // As the synchronous path keeps it.
                            if keep.is_some() {
                                let st = match &via {
                                    Via::Raw(raw) => sys::stat_fd(*raw),
                                    Via::Fd(fd) => sys::stat_fd(fd.raw_fd()),
                                    Via::At(parent, name) => sys::stat_at(parent.raw_fd(), name),
                                };
                                if let Ok(st) = st {
                                    inode.set_born(birth(&st));
                                }
                            }
                        }
                        Ok(())
                    })();
                    if let Err(errno) = result
                        && !inode.is_cancelled()
                    {
                        tracing::warn!(errno, "an acknowledged setattr failed to apply");
                    }
                    inode.attr_applied(result);
                }
            };
            let seq = self.apply.push(crate::apply::Job::of(
                crate::apply::Kind::Setattr,
                crate::apply::Keys::of(&[nodeid]),
                0,
                job,
            ));
            inode.stamp_attr_batch(seq, &batch);
            inode.settled_by(seq);
        } else {
            // Merged: this request's promise lands with the job already
            // queued, and counts as applied when that job runs.
            inode.attr_merged();
        }
        // The reply: what the guest will see from here on.
        let entry = if inode.is_pending() {
            self.pending_entry(inode, inode, nodeid)
        } else {
            let attr = self.attr_of(nodeid, inode)?;
            EntryOut {
                nodeid,
                generation: 0,
                entry_valid: 0,
                attr_valid: 0,
                entry_valid_nsec: 0,
                attr_valid_nsec: 0,
                attr,
            }
        };
        let valid_for = self.policy.attr_validity(inode.dev(), inode.ino());
        let mut out = Vec::with_capacity(fuse::ATTR_LEN + 16);
        out.extend_from_slice(&valid_for.as_secs().to_le_bytes());
        out.extend_from_slice(&valid_for.subsec_nanos().to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        entry.attr.encode(&mut out);
        Ok(Some(out))
    }

    fn setattr(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let valid = get_u32(body, 0).ok_or(linux::EINVAL)?;
        let inode = self.inode(nodeid)?;
        if self.stats.enabled() {
            self.stats.count(&format!("setattr-mask={valid:#x}"));
            // Which shapes of setattr a workload sends, once each: the async
            // path only takes some of them, and which ones arrive decides
            // whether it is taking any.
            static SEEN: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
            let mut seen = SEEN.lock().expect("seen masks poisoned");
            if !seen.contains(&valid) {
                seen.push(valid);
                tracing::info!(
                    valid = format_args!("{valid:#x}"),
                    dir = inode.is_dir,
                    symlink = inode.is_symlink,
                    "SETATTR-MASK"
                );
            }
        }
        if let Some(reply) = self.setattr_noop(&inode, nodeid, valid, body)? {
            return Ok(reply);
        }
        if let Some(reply) = self.setattr_pending(&inode, nodeid, valid, body)? {
            return Ok(reply);
        }
        // A truncate must land after every write already acknowledged, and
        // the times a `touch` sets must not be overwritten by a stale apply.
        self.settle_while(&inode, |inode| {
            inode.is_dirty() || inode.is_pending() || inode.has_pending_attrs()
        });
        let path = self.path(&inode)?;

        if valid & fuse::fattr::MODE != 0 {
            let mode = get_u32(body, 68).ok_or(linux::EINVAL)? & 0o7777;
            let network = self.volumes.network(inode.dev());
            let mut refusal = None;
            if self.volumes.keeps_permissions(inode.dev()) {
                match sys::chmod_at(libc::AT_FDCWD, &path, servable(mode, inode.is_dir)) {
                    Ok(()) => {}
                    // The server's call; the record keeps the container's.
                    Err(errno) if network && refused(errno) => refusal = Some(errno),
                    Err(errno) => return Err(errno),
                }
            }
            // Recorded where the bits are kept, and rewritten where they were
            // and are not any more, so the file's own are read again.
            if network
                || !self.volumes.keeps_permissions(inode.dev())
                || lifted(mode, inode.is_dir)
                || self.record_of(&inode, None).kept_mode().is_some()
            {
                let owner = self.recorded_owner(&inode, None).unwrap_or((0, 0));
                match self.record_owner(&inode, None, &path, owner, mode) {
                    Ok(()) => {}
                    // Taken by the file itself, which is as much as a share
                    // without extended attributes can do.
                    Err(_) if network && refusal.is_none() => {}
                    Err(errno) => return Err(refusal.unwrap_or(errno)),
                }
            }
        }

        if valid & (fuse::fattr::UID | fuse::fattr::GID) != 0 {
            // Never a host chown: this process cannot give a Mac file away,
            // and the file must stay its user's on the Mac. The container's
            // owner is recorded instead (`crate::ownership`); a chown back to
            // root clears the record, root being how the Mac user appears.
            let owner = self.recorded_owner(&inode, None).unwrap_or((0, 0));
            let wanted = self.requested_owner(valid, body, owner)?;
            if wanted != owner {
                let mut mode = self.permissions_of(&inode)?;
                // A chown drops what would let the new owner run the file
                // as the old one: setuid, and setgid where the group may
                // execute it, as Linux does for root too and as macOS would
                // were the file chowned there. The server claims that duty
                // (FUSE_HANDLE_KILLPRIV) and it is the record, not the file,
                // that changes owner, so nothing else does it.
                if !inode.is_dir {
                    let setgid = if mode & 0o010 != 0 { 0o2000 } else { 0 };
                    let dropped = mode & !(0o4000 | setgid);
                    if dropped != mode {
                        if self.volumes.keeps_permissions(inode.dev()) {
                            sys::chmod_at(libc::AT_FDCWD, &path, servable(dropped, false))?;
                        }
                        mode = dropped;
                    }
                }
                self.record_owner(&inode, None, &path, wanted, mode)?;
            }
        }

        if valid & (fuse::fattr::ATIME | fuse::fattr::MTIME) != 0 {
            // Offsets into `fuse_setattr_in`: atime 32, mtime 40, atimensec 56,
            // mtimensec 60. They are listed rather than computed because a
            // one-field slip here sets the wrong timestamp and nothing fails.
            let pick = |set: u32, now: u32, sec: usize, nsec: usize| {
                if valid & now != 0 {
                    TimeSpec::Now
                } else if valid & set != 0 {
                    match (get_u64(body, sec), get_u32(body, nsec)) {
                        (Some(s), Some(ns)) => TimeSpec::At(s as i64, ns),
                        _ => TimeSpec::Omit,
                    }
                } else {
                    TimeSpec::Omit
                }
            };
            sys::utimes_at(
                libc::AT_FDCWD,
                &path,
                pick(fuse::fattr::ATIME, fuse::fattr::ATIME_NOW, 32, 56),
                pick(fuse::fattr::MTIME, fuse::fattr::MTIME_NOW, 40, 60),
            )?;
            // An earlier modification time moves the birth time back with it,
            // and on a network share the birth time is part of who the file is.
            if self.volumes.network(inode.dev())
                && let Ok(st) = sys::stat_at(libc::AT_FDCWD, &path)
            {
                inode.set_born(birth(&st));
            }
        }

        if valid & fuse::fattr::SIZE != 0 {
            if inode.is_dir {
                return Err(linux::EISDIR);
            }
            let size = get_u64(body, 16).ok_or(linux::EINVAL)?;
            // Truncating needs a writable descriptor, resolved as a write's is.
            let file = self.file_for(nodeid, true)?;
            sys::truncate_fd(file.fd.as_raw_fd(), size)?;
        }

        let st = self.stat_of(&inode)?;
        let mut out = self.attr_reply(&st);
        if self.ownership.load(Ordering::Relaxed) {
            let mut attr = self.attr(&st);
            self.own(&inode, None, &mut attr);
            out.truncate(16);
            attr.encode(&mut out);
        }
        Ok(out)
    }

    fn readlink(&self, nodeid: u64) -> Result<Vec<u8>, i32> {
        let inode = self.inode(nodeid)?;
        if !inode.is_symlink {
            return Err(linux::EINVAL);
        }
        self.settle_while(&inode, |inode| inode.is_pending());
        let path = self.path(&inode)?;
        // The reply carries no terminator: the kernel takes the length from the
        // header, and a trailing NUL becomes part of the target.
        sys::readlink_at(libc::AT_FDCWD, &path)
    }

    /// Waits until `name` under `parent` is the host's to make: the parent
    /// exists, and nothing queued still creates or removes the name. A
    /// removal is acknowledged before it is applied, so a name made at once
    /// on the host after one (an unlink, then a mknod of the same name)
    /// found the old file still there: a FIFO, socket or device node made
    /// where one had just been unlinked failed with EEXIST, one time in
    /// six (pjdfstest rename/10).
    fn settle_name(&self, parent: &Arc<Inode>, name: &CStr) {
        self.settle_while(parent, |parent| {
            parent.is_pending()
                || parent.pending_child(name.to_bytes()).is_some()
                || parent.name_pending_gone(name.to_bytes())
        });
    }

    fn symlink(&self, parent: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let parent = self.directory(parent)?;
        let (name, rest) = get_name(body).ok_or(linux::EINVAL)?;
        let (target, _) = get_name(rest).ok_or(linux::EINVAL)?;
        let name = self.checked_name(name)?;
        let target = CString::new(target).map_err(|_| linux::EINVAL)?;
        if let Some(reply) = self.name_pending(
            &parent,
            &name,
            crate::inode::PendingKind::Symlink,
            libc::S_IFLNK as u32 | 0o777,
            Some(target.clone()),
        )? {
            return Ok(reply);
        }
        self.settle_name(&parent, &name);
        sys::symlink_at(&target, parent.reference()?.raw_fd(), &name)?;
        let entry = self.entry(&parent, &name)?;
        Ok(self.entry_reply(&entry))
    }

    fn mknod(&self, parent: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let parent = self.directory(parent)?;
        let mode = get_u32(body, 0).ok_or(linux::EINVAL)?;
        let rdev = get_u32(body, 4).ok_or(linux::EINVAL)?;
        let umask = get_u32(body, 8).unwrap_or(0);
        let (name, _) = get_name(body.get(16..).ok_or(linux::EINVAL)?).ok_or(linux::EINVAL)?;
        let name = self.checked_name(name)?;
        self.settle_name(&parent, &name);
        let kind = mode & libc::S_IFMT as u32;
        if crate::ownership::Special::applies(kind) {
            return self.make_special(&parent, &name, mode & !umask & 0o7777, kind, rdev);
        }
        parent.under_name(&name, |dir, at| {
            sys::mknod_at(dir, at, servable(mode & !umask, false), rdev)
        })?;
        let mut entry = self.entry(&parent, &name)?;
        self.keep_made(&parent, &mut entry, mode & !umask & 0o7777);
        Ok(self.entry_reply(&entry))
    }

    /// A socket or a device node, which the Mac user cannot make
    /// ([`crate::ownership::Special`]): an empty regular file in its place,
    /// and what it is in its record. A container binding a socket in a
    /// shared folder (an app server on `unix:/app/app.sock`) failed with
    /// EPERM, and so did every mknod of a device; the guest's kernel does all
    /// a socket or a node is for, so the name and the kind are all it needs
    /// of the server.
    fn make_special(
        &self,
        parent: &Arc<Inode>,
        name: &CString,
        mode: u32,
        kind: u32,
        rdev: u32,
    ) -> Result<Vec<u8>, i32> {
        let fd = parent.under_name(name, |dir, at| {
            sys::openat_path(
                dir,
                at,
                LINUX_O_CREAT | LINUX_O_EXCL | LINUX_O_NOFOLLOW | 1,
                servable(mode, false),
            )
        })?;
        let made = self.entry(parent, name).and_then(|mut entry| {
            let inode = self.registry.get(entry.nodeid).ok_or(linux::EIO)?;
            let special = crate::ownership::Special { kind, rdev };
            self.modes
                .keep_special(&inode, parent, fd.as_raw_fd(), mode, special)?;
            self.own(&inode, Some(parent), &mut entry.attr);
            Ok(entry)
        });
        match made {
            Ok(entry) => Ok(self.entry_reply(&entry)),
            Err(errno) => {
                // Not a special file without its record: no file at all.
                let _ = parent.under_name(name, |dir, at| sys::unlink_at(dir, at, false));
                Err(errno)
            }
        }
    }

    fn mkdir(&self, parent: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let parent = self.directory(parent)?;
        let mode = get_u32(body, 0).ok_or(linux::EINVAL)?;
        let umask = get_u32(body, 4).unwrap_or(0);
        let (name, _) = get_name(body.get(8..).ok_or(linux::EINVAL)?).ok_or(linux::EINVAL)?;
        let name = self.checked_name(name)?;
        let mode = mode & 0o7777 & !umask;
        if let Some(reply) = self.name_pending(
            &parent,
            &name,
            crate::inode::PendingKind::Directory,
            libc::S_IFDIR as u32 | mode,
            None,
        )? {
            return Ok(reply);
        }
        self.settle_name(&parent, &name);
        parent.under_name(&name, |dir, at| {
            sys::mkdir_at(dir, at, servable(mode, true))
        })?;
        let mut entry = self.entry(&parent, &name)?;
        self.keep_made(&parent, &mut entry, mode);
        Ok(self.entry_reply(&entry))
    }

    fn unlink(&self, parent: u64, body: &[u8], dir: bool) -> Result<Vec<u8>, i32> {
        let parent = self.directory(parent)?;
        self.settle_while(&parent, |parent| parent.is_pending());
        let (name, _) = get_name(body).ok_or(linux::EINVAL)?;
        let name = self.checked_name(name)?;
        let narrate = self.debug_name.as_deref() == Some(name.to_bytes());
        if narrate {
            tracing::warn!(parent = parent.id(), dir, pending_child = ?parent.pending_child(name.to_bytes()), gone = parent.name_pending_gone(name.to_bytes()), queued = self.apply.depth(), accepting = self.apply.accepting(), "NAME-DEBUG unlink arrived");
        }
        // A promised name has no host file yet, and its create cannot be
        // withdrawn: the guest may hold it open, and an unlinked file keeps
        // its bytes for whoever does — the server never learns about opens,
        // so it cannot tell. Settled, then removed like any other.
        self.settle_while(&parent, |parent| {
            parent.pending_child(name.to_bytes()).is_some()
        });
        if narrate {
            tracing::warn!(parent = parent.id(), host = ?parent.reference().ok().map(|r| sys::stat_at(r.raw_fd(), &name).map(|st| st.st_ino)), queued = self.apply.depth(), accepting = self.apply.accepting(), "NAME-DEBUG unlink settled");
        }
        if dir && parent.name_pending_gone(name.to_bytes()) {
            return Err(linux::ENOENT);
        }
        if dir
            && self.apply.accepting()
            && let Ok(st) = parent.under_name(&name, sys::stat_at)
            && let Some(child) = self
                .registry
                .identified(st.st_dev as i64, st.st_ino, birth(&st))
        {
            // RMDIR, acknowledged: the guest removes a directory it has
            // emptied, and its unlinks are queued ahead of this by the
            // child's key. Waiting for them made `rm -rf` synchronous at
            // the cost of every unlink: twice OrbStack. Emptiness is
            // checked here rather than trusted — a name the host holds
            // that no queued unlink accounts for is ENOTEMPTY now, not a
            // removal that quietly comes back — and the check is one
            // listing, against the four hundred microseconds the wait was.
            // A child whose create is still queued but whose removal is
            // queued after it is not an occupant: the two land in order and
            // the directory is empty by the time the rmdir runs. Counting it
            // refused `rm -rf` of a tree a slow host had not finished making
            // — reproduced on an M1 in two runs of three.
            let gone = child.pending_gone_snapshot();
            let occupied = child
                .pending_children_snapshot()
                .iter()
                .any(|(name, _)| !gone.contains(name));
            let waited = std::time::Instant::now();
            if !occupied && !child.is_pending() && self.volumes.network(child.dev()) {
                await_smb_deletes(|| self.list(child.id()));
            }
            let waited = waited.elapsed();
            if !occupied {
                if child.is_pending() {
                    // Nothing on the host yet; nothing promised inside.
                } else if let Ok(listing) = self.list(child.id())
                    && let Some(entry) = listing.iter().find(|entry| {
                        entry.name != b"." && entry.name != b".." && !gone.contains(&entry.name)
                    })
                {
                    // Said aloud: the guest believes this directory empty,
                    // and an entry the queue does not account for is either
                    // the Mac's doing or a promise this server lost.
                    let known = sys::stat_at(
                        child.reference()?.raw_fd(),
                        &CString::new(entry.name.clone()).map_err(|_| linux::EINVAL)?,
                    )
                    .ok()
                    .and_then(|st| {
                        self.registry
                            .identified(st.st_dev as i64, st.st_ino, birth(&st))
                            .map(|i| (i.id(), i))
                    });
                    tracing::warn!(
                        dir = %name.to_string_lossy(),
                        entry = %String::from_utf8_lossy(&entry.name),
                        entry_kind = entry.kind,
                        entry_nodeid = known.as_ref().map(|(id, _)| *id).unwrap_or(0),
                        entry_pending = known.as_ref().map(|(_, i)| i.is_pending()).unwrap_or(false),
                        entry_gone_inside = known.as_ref().map(|(_, i)| i.pending_gone_snapshot().len()).unwrap_or(0),
                        entry_promised_inside = known.as_ref().map(|(_, i)| i.pending_children_snapshot().len()).unwrap_or(0),
                        promised_gone = ?gone.iter().map(|n| String::from_utf8_lossy(n).into_owned()).collect::<Vec<_>>(),
                        listed = listing.len(),
                        waited_ms = waited.as_millis() as u64,
                        child = child.id(),
                        queued = self.apply.depth(),
                        held = self.deferred.map.lock().expect("held creates poisoned").len(),
                        "rmdir refused: an entry no queued removal accounts for"
                    );
                    return Err(linux::ENOTEMPTY);
                }
            } else {
                let promised = child.pending_children_snapshot();
                tracing::warn!(
                    dir = %name.to_string_lossy(),
                    promised = ?promised
                        .iter()
                        .map(|(n, id)| {
                            let state = self.registry.get(*id).map(|i| {
                                format!(
                                    "{}{}{}",
                                    if i.is_pending() { "pending" } else { "bound" },
                                    if i.is_cancelled() { ",cancelled" } else { "" },
                                    if i.is_dir { ",dir" } else { "" }
                                )
                            });
                            format!("{}#{id}:{}", String::from_utf8_lossy(n), state.unwrap_or_else(|| "forgotten".into()))
                        })
                        .collect::<Vec<_>>(),
                    promised_gone = ?gone.iter().map(|n| String::from_utf8_lossy(n).into_owned()).collect::<Vec<_>>(),
                    queued = self.apply.depth(),
                    "rmdir refused: a promised child no queued removal accounts for"
                );
                return Err(linux::ENOTEMPTY);
            }
            parent.add_pending_gone(name.to_bytes());
            let job = {
                let registry = self.registry.clone();
                let parent = parent.clone();
                let name = name.clone();
                let network = self.volumes.network(parent.dev());
                let child = child.clone();
                move || {
                    let rmdir =
                        || parent.under_name(&name, |dir, at| sys::unlink_at(dir, at, true));
                    let mut removed = rmdir();
                    if removed == Err(linux::ENOTEMPTY) && network {
                        // Unlinks queued ahead of it may have left files the
                        // SMB client is holding until they close.
                        await_smb_deletes(|| {
                            sys::Dir::from_fd(open_inode(&child, LINUX_O_DIRECTORY)?)?.read_all()
                        });
                        removed = rmdir();
                    }
                    if let Err(errno) = removed {
                        tracing::warn!(
                            errno,
                            name = %name.to_string_lossy(),
                            "an acknowledged rmdir failed to apply"
                        );
                    }
                    parent.remove_pending_gone(name.to_bytes());
                    registry.release_if_unwanted(parent.id());
                }
            };
            let seq = self.apply.push(crate::apply::Job::of(
                crate::apply::Kind::Rmdir,
                crate::apply::Keys::of(&[parent.id(), child.id()]),
                0,
                job,
            ));
            parent.settled_by(seq);
            child.settled_by(seq);
            return Ok(Vec::new());
        }
        if !dir && parent.name_pending_gone(name.to_bytes()) {
            // Already promised away; the guest's own dentry cache should have
            // stopped this, so answer what the settled state will say.
            return Err(linux::ENOENT);
        }
        if !dir && self.apply.accepting() {
            // The guest only unlinks a name it holds a positive dentry for,
            // and permission is its own check (`default_permissions`), so the
            // outcome is known now. A failure here is external interference
            // inside a millisecond window; it is logged, not silent, and the
            // next listing tells the truth.
            parent.add_pending_gone(name.to_bytes());
            // The dying name's inode — if the guest knows it — will report a
            // stale link count until the unlink applies; shadow it so GETATTR
            // waits. The stat is two microseconds against the twenty-seven
            // this path no longer spends.
            // `nodeid_for`, not `relookup`: this is the server finding its
            // own entry, not the guest looking the name up. Counting it as a
            // lookup left every unlinked file one FORGET short of release —
            // pinned in the table with its descriptor, until the sweep had
            // nothing left it was allowed to park.
            let target_out = parent.under_name(&name, sys::stat_at).ok().and_then(|st| {
                self.registry
                    .identified(st.st_dev as i64, st.st_ino, birth(&st))
            });
            if let Some(target) = &target_out {
                target.shadow_meta();
            }
            if narrate {
                tracing::warn!(parent = parent.id(), target = ?target_out.as_ref().map(|t| t.id()), "NAME-DEBUG unlink queued async, gone marked");
            }
            let job = {
                let registry = self.registry.clone();
                let parent = parent.clone();
                let name = name.clone();
                let target = target_out.clone();
                move || {
                    if let Err(errno) =
                        parent.under_name(&name, |dir, at| sys::unlink_at(dir, at, false))
                    {
                        tracing::warn!(
                            errno,
                            name = %name.to_string_lossy(),
                            "an acknowledged unlink failed to apply"
                        );
                    }
                    parent.remove_pending_gone(name.to_bytes());
                    registry.release_if_unwanted(parent.id());
                    if let Some(target) = &target {
                        target.unshadow_meta();
                    }
                }
            };
            let seq = self.apply.push(crate::apply::Job::of(
                crate::apply::Kind::Unlink,
                crate::apply::Keys::of(&[
                    parent.id(),
                    target_out.as_ref().map(|t| t.id()).unwrap_or(0),
                ]),
                0,
                job,
            ));
            parent.settled_by(seq);
            if let Some(target) = &target_out {
                target.settled_by(seq);
            }
            return Ok(Vec::new());
        }
        if dir {
            // The synchronous fallback for a directory the queue could not
            // take — not known to the registry, or the queue refusing work.
            // Its files' removals may still be queued, keyed by an inode
            // this path does not have, and a host rmdir ahead of them is
            // ENOTEMPTY for a directory the guest has emptied. Everything
            // queued lands first; this path is rare enough to afford it.
            self.apply.drain();
        }
        if narrate {
            tracing::warn!(
                parent = parent.id(),
                dir,
                "NAME-DEBUG unlink taking the synchronous path"
            );
        }
        let mut result = parent.under_name(&name, |under, at| sys::unlink_at(under, at, dir));
        if dir && result == Err(linux::ENOTEMPTY) && self.volumes.network(parent.dev()) {
            await_smb_deletes(|| listing_at(&parent, &name));
            result = parent.under_name(&name, |under, at| sys::unlink_at(under, at, dir));
        }
        if dir && result == Err(linux::ENOTEMPTY) && self.stats.enabled() {
            // What the host still holds, and what this server knows of each
            // name: the diagnostic for an `rm -rf` the guest believed had
            // emptied the directory.
            let left: Vec<String> = parent
                .under_name(&name, |dir, at| {
                    sys::openat_path(dir, at, LINUX_O_DIRECTORY, 0)
                })
                .and_then(|fd| sys::Dir::from_fd(fd)?.read_all())
                .map(|entries| {
                    entries
                        .iter()
                        .filter(|e| e.name != b"." && e.name != b"..")
                        .take(12)
                        .map(|e| {
                            let known = self.registry.identified(parent.dev(), e.ino, None);
                            format!(
                                "{}:{}",
                                String::from_utf8_lossy(&e.name),
                                known
                                    .map(|i| format!(
                                        "known#{}{}",
                                        i.id(),
                                        if i.is_pending() { ",pending" } else { "" }
                                    ))
                                    .unwrap_or_else(|| "unknown".into())
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            tracing::warn!(
                dir = %name.to_string_lossy(),
                left = ?left,
                queued = self.apply.depth(),
                held = self.deferred.map.lock().expect("held creates poisoned").len(),
                "rmdir failed on the host after a drain: entries the guest never removed"
            );
        }
        result?;
        Ok(Vec::new())
    }

    /// The asynchronous half of RENAME, for a plain file the guest knows.
    ///
    /// pnpm writes every store file under a temporary name and renames it
    /// into place: seventeen thousand renames an install, each one queued
    /// behind the file's own create and writes by the order it arrives in.
    /// The overlay says the old name is gone and the new one resolves to the
    /// same inode — pending or bound — until the job lands. Directories,
    /// flags and files the registry has never seen keep the synchronous path.
    fn rename_pending(
        &self,
        old_parent: &std::sync::Arc<Inode>,
        old: &CString,
        new_parent: &std::sync::Arc<Inode>,
        new: &CString,
    ) -> Result<Option<Vec<u8>>, i32> {
        if !self.apply.accepting() || old_parent.name_pending_gone(old.to_bytes()) {
            {
                self.stats.count("rename-none=0");
                return Ok(None);
            };
        }
        let nodeid = match old_parent.pending_child(old.to_bytes()) {
            Some(nodeid) => {
                // A held create is simply made under the new name: no
                // temporary file, no rename. The new name must be free —
                // a rename over something is a replacement, and that is the
                // queue's job to order — and the check holds the lock the
                // create is taken with.
                let retargeted = {
                    let mut held = self.deferred.map.lock().expect("held creates poisoned");
                    let free = new_parent.pending_child(new.to_bytes()).is_none()
                        && !new_parent.name_pending_gone(new.to_bytes())
                        && (new_parent.is_pending()
                            || matches!(
                                new_parent.under_name(new, sys::stat_at),
                                Err(errno) if errno == linux::ENOENT
                            ));
                    match held.get_mut(&nodeid) {
                        Some(held) if free => {
                            held.parent = new_parent.clone();
                            held.name = new.clone();
                            true
                        }
                        _ => false,
                    }
                };
                if retargeted {
                    old_parent.remove_pending_child(old.to_bytes(), nodeid);
                    self.registry.release_if_unwanted(old_parent.id());
                    new_parent.add_pending_child(new.to_bytes(), nodeid);
                    if let Some(inode) = self.registry.get(nodeid) {
                        inode.set_place(new_parent, new);
                    }
                    return Ok(Some(Vec::new()));
                }
                self.materialize_why(nodeid, 5);
                nodeid
            }
            None => {
                let st = match old_parent.under_name(old, sys::stat_at) {
                    Ok(st) => st,
                    Err(_) => {
                        self.stats.count("rename-none=1");
                        return Ok(None);
                    }
                };
                // Files and directories are promised; anything else (a
                // symlink, a device) takes the synchronous path.
                if st.st_mode & 0o170000 != 0o100000 && st.st_mode & 0o170000 != 0o040000 {
                    {
                        self.stats.count("rename-none=2");
                        return Ok(None);
                    };
                }
                match self
                    .registry
                    .identified(st.st_dev as i64, st.st_ino, birth(&st))
                {
                    Some(inode) => inode.id(),
                    None => {
                        self.stats.count("rename-none=3");
                        return Ok(None);
                    }
                }
            }
        };
        // This rename replaces whatever holds the new name, and the queue
        // orders that, but only among jobs it holds. A held create of the
        // new name is not in the queue yet, and materialized later it would
        // land on the file this rename put there: "an acknowledged create
        // failed to apply", from two pnpm threads writing the same content
        // to the same content-hash name, and from a file renamed over one a
        // container had just created (pjdfstest rename/10, whose create was
        // lost and whose renamed-away name then read as still there). So
        // the holder goes into the queue first, whichever the source is,
        // and the replacement lands after it, as on any filesystem.
        if let Some(holder) = new_parent.pending_child(new.to_bytes())
            && holder != nodeid
        {
            self.materialize_why(holder, 7);
        }
        let Some(inode) = self.registry.get(nodeid) else {
            {
                self.stats.count("rename-none=4");
                return Ok(None);
            };
        };
        // A directory is promised like a file: its children reach it by its
        // descriptor, which a rename does not disturb, and its held creates
        // by its inode. Made synchronous, a directory rename settled the
        // whole backlog first — pnpm renames every package it imports into
        // place, 1.7 ms each, a second an install.
        // Reached by its new name from here on, whichever path performs the
        // rename; a name that turns out not to be it yet fails its identity
        // check and falls back to a reopen by identity.
        inode.set_place(new_parent, new);
        // Whatever the new name held loses it; if the guest knows that
        // inode, its link count is about to change.
        let displaced = if let Some(id) = new_parent.pending_child(new.to_bytes()) {
            self.registry.get(id)
        } else {
            new_parent
                .under_name(new, sys::stat_at)
                .ok()
                .and_then(|st| {
                    self.registry
                        .identified(st.st_dev as i64, st.st_ino, birth(&st))
                })
        };
        if let Some(displaced) = &displaced {
            if displaced.is_dir {
                {
                    self.stats.count("rename-none=6");
                    return Ok(None);
                };
            }
            // Not withdrawn: a descriptor the guest holds on the displaced
            // file keeps reading it after the rename, so it must exist.
            displaced.shadow_meta();
        }
        // A promise moves with its name: the old name stops promising the
        // inode the instant the new one starts, or a listing in between
        // shows the file twice — and a rename chain leaves every step of
        // it behind until the queue catches up.
        old_parent.remove_pending_child(old.to_bytes(), nodeid);
        self.registry.release_if_unwanted(old_parent.id());
        old_parent.add_pending_gone(old.to_bytes());
        inode.promise();
        new_parent.add_pending_child(new.to_bytes(), nodeid);
        let job = {
            let registry = self.registry.clone();
            let inode = inode.clone();
            let old_parent = old_parent.clone();
            let new_parent = new_parent.clone();
            let old = old.clone();
            let new = new.clone();
            let displaced = displaced.clone();
            move || {
                let rename = || {
                    old_parent.under_name(&old, |old_dir, old_at| {
                        new_parent.under_name(&new, |new_dir, new_at| {
                            sys::rename_at(old_dir, old_at, new_dir, new_at, 0)
                        })
                    })
                };
                let mut renamed = rename();
                // An SMB server now and then refuses a rename with ENOENT
                // while its source is there and its target free, and takes
                // it a few milliseconds later: with four Postgres at once on
                // one share, about once a run, on the cache file every backend
                // replaces, and never with one alone. Acknowledged, it has to
                // land; tried again in this job, it stays ordered among the
                // others on its names.
                if renamed == Err(linux::ENOENT) && registry.identifies_by_birth(new_parent.dev()) {
                    for attempt in 0..8u32 {
                        if old_parent.under_name(&old, sys::stat_at).is_err() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5 << attempt.min(4)));
                        renamed = rename();
                        tracing::debug!(
                            attempt,
                            ok = renamed.is_ok(),
                            "a refused rename tried again"
                        );
                        if renamed != Err(linux::ENOENT) {
                            break;
                        }
                    }
                }
                match renamed {
                    Ok(()) => {
                        if registry.identifies_by_birth(new_parent.dev())
                            && let Ok(st) = new_parent.under_name(&new, sys::stat_at)
                        {
                            registry.renumber(nodeid, st.st_dev as i64, st.st_ino, birth(&st));
                        }
                    }
                    Err(errno) => tracing::warn!(
                        errno,
                        from = %old.to_string_lossy(),
                        to = %new.to_string_lossy(),
                        "an acknowledged rename failed to apply"
                    ),
                }
                old_parent.remove_pending_gone(old.to_bytes());
                registry.release_if_unwanted(old_parent.id());
                new_parent.remove_pending_child(new.to_bytes(), nodeid);
                registry.release_if_unwanted(new_parent.id());
                if inode.unpromise() {
                    registry.release_if_unwanted(nodeid);
                }
                if let Some(displaced) = &displaced {
                    displaced.unshadow_meta();
                }
            }
        };
        let seq = self.apply.push(crate::apply::Job::of(
            crate::apply::Kind::Rename,
            crate::apply::Keys::of(&[
                old_parent.id(),
                new_parent.id(),
                inode.id(),
                displaced.as_ref().map(|d| d.id()).unwrap_or(0),
            ]),
            0,
            job,
        ));
        old_parent.settled_by(seq);
        new_parent.settled_by(seq);
        inode.settled_by(seq);
        if let Some(displaced) = &displaced {
            displaced.settled_by(seq);
        }
        Ok(Some(Vec::new()))
    }

    fn rename(&self, parent: u64, body: &[u8], two: bool) -> Result<Vec<u8>, i32> {
        let t0 = std::time::Instant::now();
        let phase =
            |k: &str, t: std::time::Instant| self.stats.add(k, t.elapsed().as_micros() as u64);
        let old_parent = self.directory(parent)?;
        let newdir = self.resolve(get_u64(body, 0).ok_or(linux::EINVAL)?);
        let (flags, names) = if two {
            (
                get_u32(body, 8).ok_or(linux::EINVAL)?,
                body.get(16..).ok_or(linux::EINVAL)?,
            )
        } else {
            (0, body.get(8..).ok_or(linux::EINVAL)?)
        };
        let new_parent = self.directory(newdir)?;
        let (old, rest) = get_name(names).ok_or(linux::EINVAL)?;
        let (new, _) = get_name(rest).ok_or(linux::EINVAL)?;
        let old = self.checked_name(old)?;
        let new = self.checked_name(new)?;
        self.settle_while(&old_parent, |parent| parent.is_pending());
        self.settle_while(&new_parent, |parent| parent.is_pending());
        self.carry_mark(&old_parent, &new_parent);
        phase("rename-us-1-parents", t0);
        let t1 = std::time::Instant::now();
        if flags == 0
            && let Some(reply) = self.rename_pending(&old_parent, &old, &new_parent, &new)?
        {
            phase("rename-us-2-promised", t1);
            phase("rename-us-total", t0);
            self.stats.count("rename=promised");
            return Ok(reply);
        }
        phase("rename-us-2-nopromise", t1);
        let t2 = std::time::Instant::now();
        self.stats.count("rename=sync");
        self.settle_while(&old_parent, |parent| {
            parent.pending_child(old.to_bytes()).is_some()
                || parent.name_pending_gone(old.to_bytes())
        });
        self.settle_while(&new_parent, |parent| {
            parent.pending_child(new.to_bytes()).is_some()
                || parent.name_pending_gone(new.to_bytes())
        });
        // A directory the rename would replace must be empty, and what the
        // guest has made in it may not be on the host yet: renamed over a
        // directory holding only a create that was still held, the rename
        // succeeded where Linux says ENOTEMPTY, and the create then failed
        // for want of its directory, its file lost (pjdfstest rename/20).
        // Its children go to the host first, and the host answers.
        if let Ok(st) = new_parent.under_name(&new, sys::stat_at)
            && st.st_mode & libc::S_IFMT == libc::S_IFDIR
            && let Some(target) = self
                .registry
                .identified(st.st_dev as i64, st.st_ino, birth(&st))
        {
            self.materialize_children(&target);
            self.settle_while(&target, |dir| dir.has_promises());
        }
        phase("rename-us-3-settle-names", t2);
        let t3 = std::time::Instant::now();
        // What the rename moves is found before it and placed after it,
        // on every volume. A file holds no descriptor, so its place is how
        // the next request on it is served, and the guest, whose own rename
        // moved its name, never looks it up again to correct it. Placed only
        // where it had to be renumbered (Samba without file ids), a file
        // renamed into place on any other volume was opened by its old name:
        // `ENOENT`, or the next file made there (`ESTALE`), and on SMB with
        // file ids 30 of 100 WAL segments failed m16. An exchange moves both.
        let identify = |dir: &Arc<Inode>, name: &CStr| {
            dir.under_name(name, sys::stat_at).ok().and_then(|st| {
                self.registry
                    .identified(st.st_dev as i64, st.st_ino, birth(&st))
            })
        };
        let moved = identify(&old_parent, &old);
        let swapped = (flags & crate::fuse::rename::EXCHANGE != 0)
            .then(|| identify(&new_parent, &new))
            .flatten();
        old_parent.under_name(&old, |old_dir, old_at| {
            new_parent.under_name(&new, |new_dir, new_at| {
                sys::rename_at(old_dir, old_at, new_dir, new_at, flags)
            })
        })?;
        for (inode, parent, name) in [(moved, &new_parent, &new), (swapped, &old_parent, &old)] {
            let Some(inode) = inode else { continue };
            inode.set_place(parent, name);
            // Renumbered too, where its volume numbers files by name.
            if self.registry.identifies_by_birth(parent.dev())
                && let Ok(st) = parent.under_name(name, sys::stat_at)
            {
                self.registry
                    .renumber(inode.id(), st.st_dev as i64, st.st_ino, birth(&st));
            }
        }
        phase("rename-us-4-host", t3);
        phase("rename-us-total", t0);
        Ok(Vec::new())
    }

    fn link(&self, parent: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let parent = self.directory(parent)?;
        self.settle_while(&parent, |parent| parent.is_pending());
        let oldnodeid = self.resolve(get_u64(body, 0).ok_or(linux::EINVAL)?);
        let target = self.inode(oldnodeid)?;
        let (name, _) = get_name(body.get(8..).ok_or(linux::EINVAL)?).ok_or(linux::EINVAL)?;
        let name = self.checked_name(name)?;
        if let Some(reply) = self.link_pending(&parent, &target, oldnodeid, &name)? {
            return Ok(reply);
        }
        self.settle_while(&target, |target| target.is_pending() || target.is_dirty());
        self.settle_while(&parent, |parent| {
            parent.pending_child(name.to_bytes()).is_some()
                || parent.name_pending_gone(name.to_bytes())
        });
        // `linkat` has no descriptor-only form on macOS, so the source is named
        // by its live path — which is correct even if it has been renamed since
        // the guest looked it up.
        let source = self.path(&target)?;
        parent.under_name(&name, |dir, at| {
            sys::link_at(libc::AT_FDCWD, &source, dir, at)
        })?;
        let entry = self.entry(&parent, &name)?;
        Ok(self.entry_reply(&entry))
    }

    /// The asynchronous half of MKDIR and SYMLINK: a fresh name acknowledged
    /// with a pending inode of the right kind, the syscall queued behind the
    /// parent's own making by key.
    ///
    /// A pnpm install makes twelve thousand directories and five thousand
    /// symlinks, each one synchronously a hundred microseconds of APFS on
    /// the request thread — in the same directories the clone workers were
    /// filling, so every one was also contention. A directory that is still
    /// a promise holds nothing but promises: lookups and listings under it
    /// are answered from its overlay, and anything that needs its
    /// descriptor settles it first.
    fn name_pending(
        &self,
        parent: &std::sync::Arc<Inode>,
        name: &CString,
        kind: crate::inode::PendingKind,
        mode: u32,
        target: Option<CString>,
    ) -> Result<Option<Vec<u8>>, i32> {
        if !self.apply.accepting() {
            return Ok(None);
        }
        if parent.pending_child(name.to_bytes()).is_some() {
            return Err(linux::EEXIST);
        }
        // A pending parent has nothing in it the overlay does not know.
        if !parent.is_pending() && !parent.name_pending_gone(name.to_bytes()) {
            match parent.under_name(name, sys::stat_at) {
                Err(errno) if errno == linux::ENOENT => {}
                other => {
                    if self.debug_name.as_deref() == Some(name.to_bytes()) {
                        tracing::warn!(parent = parent.id(), host = ?other.map(|st| st.st_ino), "NAME-DEBUG mkdir declined the async path: the host has the name");
                    }
                    return Ok(None);
                }
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let born = (now.as_secs() as i64, now.subsec_nanos() as i64);
        let meta = crate::inode::PendingMeta {
            mode,
            born,
            atime: born,
            mtime: born,
        };
        let (nodeid, inode) = self.registry.insert_pending(parent.dev(), meta, kind);
        inode.set_place(parent, name);
        if let Some(target) = &target {
            // A symlink's size is its target's length; the overlay says so
            // until the host does.
            inode.write_acked(target.as_bytes().len() as u64);
        }
        parent.add_pending_child(name.to_bytes(), nodeid);
        if self.debug_name.as_deref() == Some(name.to_bytes()) {
            tracing::warn!(
                parent = parent.id(),
                nodeid,
                queued = self.apply.depth(),
                "NAME-DEBUG mkdir acknowledged, pending child added"
            );
        }
        // The reply before the push: the promise is complete now, and a
        // job that runs before the reply is built would have bound the
        // inode out from under it. The pending inode was born with the one
        // lookup this reply is.
        let reply = self.entry_reply(&self.pending_entry(parent, &inode, nodeid));
        let job = {
            let debug = self.debug_name.as_deref() == Some(name.to_bytes());
            let registry = self.registry.clone();
            let parent = parent.clone();
            let inode = inode.clone();
            let name = name.clone();
            let is_symlink = matches!(kind, crate::inode::PendingKind::Symlink);
            let keep = (!is_symlink).then(|| self.modes.clone());
            let network = self.volumes.network(parent.dev());
            move || {
                let result = (|| {
                    let fd = parent.under_name(&name, |dir, at| {
                        match &target {
                            Some(target) => sys::symlink_at(target, dir, at)?,
                            None => {
                                let mode = inode.pending_meta().map(|m| m.mode).unwrap_or(mode);
                                sys::mkdir_at(dir, at, servable(mode & 0o7777, true))?;
                            }
                        }
                        sys::open_reference(dir, at, is_symlink)
                    })?;
                    let st = sys::stat_fd(fd.as_raw_fd())?;
                    Ok((fd, st))
                })();
                match result {
                    Ok((fd, st)) => {
                        if debug {
                            tracing::warn!(
                                nodeid,
                                ino = st.st_ino,
                                "NAME-DEBUG mkdir job applied, binding"
                            );
                        }
                        let kept = inode.pending_meta().map_or(mode, |meta| meta.mode);
                        if let Some(modes) = &keep
                            && (network || lifted(kept, true))
                        {
                            modes.keep(&inode, Some(&parent), fd.as_raw_fd(), kept & 0o7777);
                        }
                        registry.bind_pending(
                            nodeid,
                            &inode,
                            fd,
                            st.st_dev as i64,
                            st.st_ino,
                            birth(&st),
                        );
                    }
                    Err(errno) => {
                        tracing::warn!(
                            errno,
                            name = %name.to_string_lossy(),
                            "an acknowledged mkdir or symlink failed to apply"
                        );
                        inode.bind_failed(errno);
                        registry.release_if_unwanted(inode.id());
                    }
                }
                if target.is_some() {
                    inode.write_applied(Ok(()));
                }
                parent.remove_pending_child(name.to_bytes(), nodeid);
                registry.release_if_unwanted(parent.id());
            }
        };
        let seq = self.apply.push(crate::apply::Job::of(
            if matches!(kind, crate::inode::PendingKind::Symlink) {
                crate::apply::Kind::Symlink
            } else {
                crate::apply::Kind::Mkdir
            },
            crate::apply::Keys::of(&[parent.id(), nodeid]),
            0,
            job,
        ));
        parent.settled_by(seq);
        inode.settled_by(seq);
        Ok(Some(reply))
    }

    /// The asynchronous half of LINK: acknowledged with the target's own
    /// entry under the new name, the `linkat` queued behind whatever the
    /// target still has queued.
    ///
    /// pnpm's import when clones are not on offer — which is every other
    /// Docker on a Mac, and so what the comparison is against — is a
    /// hardlink from its store for every file it installs, sixty thousand
    /// an install. Served synchronously each one waited for the store
    /// file's own create and write to land at the back of a full window:
    /// three hundred microseconds a link, seventeen seconds an install.
    /// Queued, it costs the acknowledgement; the job orders itself behind
    /// the target's create by sharing its key, and needs nothing settled.
    fn link_pending(
        &self,
        parent: &std::sync::Arc<Inode>,
        target: &std::sync::Arc<Inode>,
        nodeid: u64,
        name: &CString,
    ) -> Result<Option<Vec<u8>>, i32> {
        if !self.apply.accepting() || target.is_dir || target.is_cancelled() {
            return Ok(None);
        }
        if parent.pending_child(name.to_bytes()).is_some() {
            // Promised to someone: settled, the host would say the same.
            return Err(linux::EEXIST);
        }
        if !parent.name_pending_gone(name.to_bytes()) {
            match parent.under_name(name, sys::stat_at) {
                Err(errno) if errno == linux::ENOENT => {}
                _ => return Ok(None),
            }
        }
        self.materialize_why(nodeid, 6);
        target.link_acked();
        target.promise();
        parent.add_pending_child(name.to_bytes(), nodeid);
        let job = {
            let registry = self.registry.clone();
            let parent = parent.clone();
            let target = target.clone();
            let name = name.clone();
            move || {
                // Landed and withdrawn as one, as a stat sees it (`attr_of`).
                let gate = target.link_gate_exclusive();
                let result = (|| {
                    // Bound by now, or its create failed — and a provisional
                    // number names nothing on the volume.
                    if target.is_pending() || target.ino() & crate::inode::PROVISIONAL_INO != 0 {
                        return Err(linux::ESTALE);
                    }
                    let source = sys::c_path(&std::path::PathBuf::from(format!(
                        "/.vol/{}/{}",
                        target.dev(),
                        target.ino()
                    )))?;
                    parent.under_name(&name, |dir, at| {
                        sys::link_at(libc::AT_FDCWD, &source, dir, at)
                    })
                })();
                target.link_applied();
                drop(gate);
                if let Err(errno) = result {
                    tracing::warn!(
                        errno,
                        name = %name.to_string_lossy(),
                        "an acknowledged link failed to apply"
                    );
                }
                parent.remove_pending_child(name.to_bytes(), nodeid);
                registry.release_if_unwanted(parent.id());
                if target.unpromise() {
                    registry.release_if_unwanted(nodeid);
                }
            }
        };
        let seq = self.apply.push(crate::apply::Job::of(
            crate::apply::Kind::Link,
            crate::apply::Keys::of(&[parent.id(), nodeid]),
            0,
            job,
        ));
        parent.settled_by(seq);
        target.settled_by(seq);
        // Held by the link's own promise, it cannot have been released.
        let entry = self
            .answer_promise(parent, target, nodeid)?
            .ok_or(linux::ESTALE)?;
        Ok(Some(self.entry_reply(&entry)))
    }

    /// What the guest may do with the page cache of a file it just created.
    ///
    /// CREATE is the one open the guest still reports, because it is also a
    /// name change; every later open of the same file happens without telling
    /// us at all. `FOPEN_KEEP_CACHE` matches what the kernel assumes for those,
    /// so a file behaves the same whether or not the process that opened it was
    /// the one that made it.
    fn created_file_flags(&self) -> u32 {
        if self.policy.timings().attr.is_zero() {
            0
        } else {
            fuse::fopen::KEEP_CACHE
        }
    }

    /// The descriptor an operation should act on.
    ///
    /// The guest stopped reporting opens, so every `fh` it sends is zero and
    /// the inode is the only thing identifying the file: the descriptor is
    /// ours to find or make.
    /// Which files the guest has open (guest patch 0057). Each is held from
    /// the batch that says it opened until the one that says it closed, so a
    /// Mac program deleting it or saving over it leaves the guest reading
    /// what it opened, as a local file would. A file whose create is still
    /// queued has no host file to hold yet: it is counted now, and held by
    /// the first descriptor opened for it (`file_for`).
    fn notices(&self, body: &[u8]) -> Result<Vec<u8>, i32> {
        for entry in body.as_chunks::<16>().0 {
            let (nodeid, delta) = entry.split_at(8);
            let nodeid = u64::from_le_bytes(nodeid.try_into().expect("eight bytes"));
            let delta = i64::from_le_bytes(delta.try_into().expect("eight bytes"));
            let Ok(inode) = self.inode(nodeid) else {
                continue;
            };
            if inode.is_dir {
                continue;
            }
            let opened = {
                let mut pin = inode.open.lock().expect("open pin poisoned");
                let was = pin.count;
                pin.count += delta;
                if pin.count <= 0 {
                    pin.file = None;
                }
                was <= 0 && pin.count > 0 && pin.file.is_none()
            };
            if opened && !inode.is_promised() {
                // Read-write where it can be, so the guest's writes through
                // it after a deletion land in the file it has open.
                let _ = self
                    .file_for(nodeid, true)
                    .or_else(|_| self.file_for(nodeid, false));
            }
        }
        Ok(Vec::new())
    }

    fn file_for(&self, nodeid: u64, need_write: bool) -> Result<Arc<OpenFile>, i32> {
        if let Some(cached) = self.open_cache.file(nodeid, need_write) {
            return Ok(cached);
        }
        let inode = self.inode(nodeid)?;
        if inode.is_dir {
            return Err(linux::EISDIR);
        }
        let held = inode.open.lock().expect("open pin poisoned").file.clone();
        if let Some(file) = held.filter(|file| file.writable || !need_write) {
            self.open_cache
                .put_file(nodeid, file.clone(), inode.remote().cloned());
            return Ok(file);
        }
        // A name the guest was given by a queued rename or link is one the
        // host does not have yet, and a file whose descriptor was parked is
        // reopened by it: Postgres's fsync of a WAL segment it had just
        // renamed into place failed with ENOENT. The job lands first.
        self.settle_while(&inode, |inode| inode.is_promised());
        // Read-write when a write is coming, read-only otherwise: most files
        // are only ever read, and asking for write access to a read-only file
        // fails outright rather than degrading.
        let flags = if need_write { 2 } else { 0 };
        let fd = open_inode(&inode, flags)?;
        let file = Arc::new(OpenFile {
            fd,
            readable: true,
            writable: need_write,
        });
        {
            let mut pin = inode.open.lock().expect("open pin poisoned");
            if pin.count > 0
                && pin
                    .file
                    .as_ref()
                    .is_none_or(|held| !held.writable && need_write)
            {
                pin.file = Some(file.clone());
            }
        }
        self.open_cache
            .put_file(nodeid, file.clone(), inode.remote().cloned());
        Ok(file)
    }

    /// The listing a READDIR should serve from.
    fn dir_for(&self, nodeid: u64) -> Result<Arc<OpenDir>, i32> {
        if let Some(cached) = self.open_cache.directory(nodeid) {
            return Ok(cached);
        }
        let dir = Arc::new(OpenDir {
            nodeid,
            entries: std::sync::Mutex::new(Vec::new()),
            complete: std::sync::atomic::AtomicBool::new(false),
        });
        self.open_cache.put_directory(nodeid, dir.clone());
        Ok(dir)
    }

    /// Reads a directory in full, from wherever it now lives.
    fn list(&self, nodeid: u64) -> Result<Vec<sys::DirEntry>, i32> {
        let inode = self.directory(nodeid)?;
        // A fresh descriptor per listing, and that is not waste: a dup of
        // the reference shares its offset with every other dup, and two
        // threads listing one directory — ripgrep, pnpm's workers — then
        // advance one offset between them and each gets half the entries.
        // Measured as ripgrep at 87% of native instead of 97%, and a pnpm
        // install that failed its second repetition.
        let fd = open_inode(&inode, LINUX_O_DIRECTORY)?;
        sys::Dir::from_fd(fd)?.read_all()
    }

    /// A whole-file clone of one inode over another name (guest patch 0005).
    ///
    /// The reply to pnpm's FICLONE probe, and the reason its imports run in
    /// clone mode on the share the way they do on the Mac itself.
    ///
    /// Queued, like every other mutation, and that was measured rather than
    /// assumed. An APFS clone costs fifty to a hundred microseconds however
    /// its source is named (the syscall is the whole job; its other phases
    /// time at seven), and pnpm makes sixty thousand an install. Served on
    /// the request thread instead, four wide as libuv issues them, the guest
    /// waited a hundred and eighteen microseconds for each one and the
    /// install took ten seconds against eight. Hardlinks, pnpm's fallback on
    /// every other Docker, cost a hundred and sixty-six each on APFS — twice
    /// a clone — and took seventeen.
    fn clone_over(&self, caller: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let t0 = std::time::Instant::now();
        let phase =
            |k: &str, t: std::time::Instant| self.stats.add(k, t.elapsed().as_micros() as u64);
        // Both name nodeids in the body, not the header, so the dispatch-time
        // resolution has not seen them: the source may be the guest's open
        // descriptor on a file a clone has since replaced.
        let nodeid_in = self.resolve(get_u64(body, 0).ok_or(linux::EINVAL)?);
        let parent_out = self.resolve(get_u64(body, 8).ok_or(linux::EINVAL)?);
        // The source's size and mode, as the guest knows them: a file the
        // guest wrote through this server has exactly the size it says, and
        // saying so spares a stat of a source that may be parked.
        let told_size = get_u64(body, 16).ok_or(linux::EINVAL)?;
        let told_mode = get_u32(body, 24).ok_or(linux::EINVAL)?;
        let (name, _) = get_name(body.get(32..).ok_or(linux::EINVAL)?).ok_or(linux::EINVAL)?;
        let name = self.checked_name(name)?;
        let source = self.inode(nodeid_in)?;
        let parent = self.directory(parent_out)?;
        // The source's path is stable once the file exists; its queued writes
        // need no waiting for, because the clone joins the same queue behind
        // them and lands after they do.
        self.settle_while(&source, |source| source.is_pending());
        phase("clone-us-1-resolve-settle-path", t0);
        let t1 = std::time::Instant::now();
        // The source by descriptor: the one a recent write left in the open
        // cache, else the inode's own. The clone then names no path for it.
        // The source by descriptor when one is to hand — a recent write's in
        // the open cache, else the inode's own — and otherwise by its
        // parent's descriptor and its name. The third is the stock-Mac case:
        // past the descriptor budget the store is parked, and reviving a
        // parked file just to fstat it was a reopen by path on the serial
        // track, four seconds of a seven-second install on an M1. By name
        // the stat is one syscall, and the job opens the source itself, on
        // a worker.
        enum Source {
            Cached(std::sync::Arc<OpenFile>),
            Held(crate::inode::Reference),
            At(crate::inode::Reference, CString),
        }
        let source_fd = match self.open_cache.file(nodeid_in, false) {
            Some(file) if file.readable => Source::Cached(file),
            _ => match source.locate()? {
                crate::inode::Located::Fd(reference) => Source::Held(reference),
                crate::inode::Located::At(parent_ref, name) => Source::At(parent_ref, name),
            },
        };
        let (size, mode) = if told_mode & 0o170000 == 0o100000 {
            (source.overlay_size(told_size), told_mode)
        } else {
            let st = match &source_fd {
                Source::Cached(file) => sys::stat_fd(file.fd.as_raw_fd())?,
                Source::Held(reference) => sys::stat_fd(reference.raw_fd())?,
                Source::At(parent_ref, name) => sys::stat_at(parent_ref.raw_fd(), name)?,
            };
            (source.overlay_size(st.st_size as u64), st.st_mode as u32)
        };
        // The path is only for cloning from a descriptor the kernel refuses
        // (an event-only reference), and only that case pays for it.
        let source_path = match &source_fd {
            Source::Held(_) => Some(self.path(&source)?),
            _ => None,
        };
        phase("clone-us-2-fd-stat", t1);
        let t2 = std::time::Instant::now();
        if !self.apply.accepting() {
            self.settle_while(&source, |source| source.is_dirty());
            let tmp = sys::c_path(&std::path::PathBuf::from(format!(
                ".lighter-clone-{}",
                std::process::id() as u64 ^ nodeid_in
            )))?;
            let source_path = match &source_path {
                Some(path) => path.clone(),
                None => self.path(&source)?,
            };
            parent.under(|parent_ref, prefix| {
                let tmp = crate::inode::join(prefix, &tmp);
                let at = crate::inode::join(prefix, &name);
                sys::clonefile_at(&source_path, parent_ref.raw_fd(), &tmp)?;
                if let Err(e) =
                    sys::rename_at(parent_ref.raw_fd(), &tmp, parent_ref.raw_fd(), &at, 0)
                {
                    let _ = sys::unlink_at(parent_ref.raw_fd(), &tmp, false);
                    return Err(e);
                }
                Ok(())
            })?;
            let mut out = Vec::with_capacity(8);
            out.extend_from_slice(&size.to_le_bytes());
            return Ok(out);
        }
        #[allow(non_snake_case)]
        let COPY_INSTEAD_OF_CLONE_MAX = self.copy_max;
        // Acknowledged: the destination is a pending inode with the source's
        // size and mode, and the guest's re-lookup of the name (patch 0005
        // invalidates the dentry) resolves to it until the clone lands.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let born = (now.as_secs() as i64, now.subsec_nanos() as i64);
        let meta = crate::inode::PendingMeta {
            mode,
            born,
            atime: born,
            mtime: born,
        };
        // A destination whose create is still queued is withdrawn: the
        // clone replaces it before it ever existed, and the queue is spared
        // a create, a clone to a temporary and a rename — the three
        // operations pnpm's open-then-FICLONE import used to cost.
        let displaced = if let Some(old) = parent.pending_child(name.to_bytes()) {
            self.registry.get(old)
        } else if parent.is_pending() {
            None
        } else {
            parent.under_name(&name, sys::stat_at).ok().and_then(|st| {
                self.registry
                    .identified(st.st_dev as i64, st.st_ino, birth(&st))
            })
        };
        // The guest keeps its dentry and inode across the clone and reads
        // the result through the nodeid it already holds, so whatever it
        // holds is forwarded: the create this clone displaces, else the
        // inode the request itself named. The replacement's own lookup count
        // (one, from `insert_pending`) is held on the old inode's behalf and
        // released when the guest forgets it (`Registry::forget`).
        let displaced = displaced.or_else(|| {
            self.registry
                .get(self.resolve(caller))
                .filter(|inode| !inode.is_dir)
        });
        let (nodeid, dest) =
            self.registry
                .insert_pending(parent.dev(), meta, crate::inode::PendingKind::File);
        phase("clone-us-3-displaced", t2);
        let t3 = std::time::Instant::now();
        dest.set_place(&parent, &name);
        if displaced.is_none() {
            // Nothing holds the old name — a caller that named no file of
            // its own — so the reply is a size, not an entry, and the count
            // `insert_pending` took is returned (`Registry::unname`).
            self.registry.unname(nodeid);
        }
        if let Some(old) = &displaced {
            // The guest's descriptor on the old file keeps working, and sees
            // the clone — as FICLONE promises — because the old inode now
            // answers with the new one. A create still held back is
            // withdrawn for nothing (`materialize`); one already queued is
            // cancelled, and skips itself if it has not run.
            if old.is_pending() && self.withdraw(old.id()) {
                old.bind_failed(linux::ENOENT);
                self.registry.release_if_unwanted(old.id());
                parent.remove_pending_child(name.to_bytes(), old.id());
                self.registry.release_if_unwanted(parent.id());
            }
            old.cancel_pending();
            old.forward_to(nodeid);
        }
        dest.write_acked(size);
        parent.add_pending_child(name.to_bytes(), nodeid);
        phase("clone-us-4-pending", t3);
        let t4 = std::time::Instant::now();
        let job = {
            let registry = self.registry.clone();
            let parent = parent.clone();
            let dest = dest.clone();
            let name = name.clone();
            move || {
                let result = parent.under(|parent_ref, prefix| {
                    let dest_at = crate::inode::join(prefix, &name);
                    // Straight to the name when nothing holds it — the
                    // common case, pnpm importing into a fresh store — and
                    // the rename is saved: forty-seven microseconds of APFS
                    // per import, fifty thousand imports an install. Only
                    // a name that is taken goes through a temporary, so the
                    // replacement stays atomic.
                    // A small file is copied rather than cloned. An APFS
                    // clone costs sixty to a hundred microseconds whatever
                    // is done around it, and — measured, three workers,
                    // seventy-six thousand imports — the volume serves no
                    // more of them per second for being asked in parallel.
                    // A create with the bytes written into it costs about
                    // the same alone and does scale across directories,
                    // which is how pnpm's four import threads arrive. The
                    // space a copy costs is bounded by the size cap; a large
                    // file is cloned, and shares its blocks as FICLONE
                    // promises.
                    // A descriptor to read or clone from. The cached one
                    // serves as it is; a parked source is opened read-only
                    // by its name, here on the worker; the event-only
                    // reference cannot be read and is reopened by identity
                    // when that is what there is.
                    let opened;
                    let raw = match &source_fd {
                        Source::Cached(file) if file.readable => file.fd.as_raw_fd(),
                        Source::At(parent_ref, name) => {
                            opened =
                                sys::openat_path(parent_ref.raw_fd(), name, LINUX_O_NOFOLLOW, 0)?;
                            opened.as_raw_fd()
                        }
                        Source::Held(reference) => {
                            opened = sys::reopen(
                                reference.raw_fd(),
                                0,
                                0,
                                !registry.identifies_by_birth(parent.dev()),
                            )?;
                            opened.as_raw_fd()
                        }
                        Source::Cached(file) => {
                            opened = sys::reopen(
                                file.fd.as_raw_fd(),
                                0,
                                0,
                                !registry.identifies_by_birth(parent.dev()),
                            )?;
                            opened.as_raw_fd()
                        }
                    };
                    let bytes = if size <= COPY_INSTEAD_OF_CLONE_MAX {
                        let mut bytes = Vec::with_capacity(size as usize);
                        let mut chunk = vec![0u8; 64 << 10];
                        loop {
                            let n = sys::read_at(raw, &mut chunk, bytes.len() as u64)?;
                            if n == 0 {
                                break;
                            }
                            bytes.extend_from_slice(&chunk[..n]);
                        }
                        Some(bytes)
                    } else {
                        None
                    };
                    // A copy keeps the descriptor it wrote through: the
                    // chmod, the utimes and the identity stat that follow
                    // go through it rather than through three more path
                    // lookups, a quarter of the job on an M1.
                    let made: std::cell::Cell<Option<std::os::fd::OwnedFd>> =
                        std::cell::Cell::new(None);
                    let clone = |name: &CString| {
                        if let Some(bytes) = &bytes {
                            const LINUX_O_WRONLY: u32 = 1;
                            let fd = sys::openat_path(
                                parent_ref.raw_fd(),
                                name,
                                LINUX_O_WRONLY | LINUX_O_CREAT | LINUX_O_EXCL,
                                mode & 0o7777,
                            )?;
                            write_fully(fd.as_raw_fd(), bytes, 0)?;
                            made.set(Some(fd));
                            return Ok(());
                        }
                        match sys::fclonefile_at(raw, parent_ref.raw_fd(), name) {
                            // A descriptor the kernel will not clone from
                            // (an event-only reference, say): by path, as
                            // before.
                            Err(e) if e == linux::EBADF || e == linux::EACCES => {
                                let path = source_path.as_ref().ok_or(e)?;
                                sys::clonefile_at(path, parent_ref.raw_fd(), name)
                            }
                            other => other,
                        }
                    };
                    match clone(&dest_at) {
                        Ok(()) => {}
                        Err(e)
                            if e == linux::EEXIST
                                && sys::unlink_at(parent_ref.raw_fd(), &dest_at, false).is_ok()
                                && clone(&dest_at).is_ok() => {}
                        Err(e) if e == linux::EEXIST => {
                            // Unlink-then-clone was refused; the atomic route.
                            // Unique per job: one source is cloned to many
                            // names at once, and a temporary keyed on the
                            // source alone collides.
                            let tmp = sys::c_path(&std::path::PathBuf::from(format!(
                                ".lighter-clone-{}-{}",
                                std::process::id(),
                                nodeid
                            )))?;
                            let tmp = crate::inode::join(prefix, &tmp);
                            clone(&tmp)?;
                            if let Err(e) = sys::rename_at(
                                parent_ref.raw_fd(),
                                &tmp,
                                parent_ref.raw_fd(),
                                &dest_at,
                                0,
                            ) {
                                let _ = sys::unlink_at(parent_ref.raw_fd(), &tmp, false);
                                return Err(e);
                            }
                        }
                        Err(e) => return Err(e),
                    }
                    // A chmod or utimes acknowledged while the clone was
                    // queued lands here, by name, in the same pass — libuv
                    // utimes every file it copies — and its own job then has
                    // only bookkeeping to do. Ordered behind this job by the
                    // inode's key, so it cannot run first.
                    let made = made.take();
                    if let Some(values) = dest.open_attr_batch_values() {
                        let mut change = values.lock().expect("attr batch poisoned");
                        if !change.landed {
                            if let Some(mode) = change.mode {
                                match &made {
                                    Some(fd) => sys::chmod_fd(fd.as_raw_fd(), mode)?,
                                    None => sys::chmod_at(parent_ref.raw_fd(), &dest_at, mode)?,
                                }
                            }
                            if change.atime.is_some() || change.mtime.is_some() {
                                let at = |t: Option<(i64, i64)>| match t {
                                    Some((s, ns)) => TimeSpec::At(s, ns as u32),
                                    None => TimeSpec::Omit,
                                };
                                match &made {
                                    Some(fd) => sys::utimes_fd(
                                        fd.as_raw_fd(),
                                        at(change.atime),
                                        at(change.mtime),
                                    )?,
                                    None => sys::utimes_at(
                                        parent_ref.raw_fd(),
                                        &dest_at,
                                        at(change.atime),
                                        at(change.mtime),
                                    )?,
                                }
                            }
                            change.landed = true;
                        }
                    }
                    // One stat for the identity; no descriptor kept. The
                    // clone is bound parked (see `Inode::bind_parked`), and
                    // the first operation that needs it open opens it.
                    match &made {
                        Some(fd) => sys::stat_fd(fd.as_raw_fd()),
                        None => sys::stat_at(parent_ref.raw_fd(), &dest_at),
                    }
                });
                match result {
                    Ok(st) => {
                        registry.bind_pending_parked(
                            nodeid,
                            &dest,
                            st.st_dev as i64,
                            st.st_ino,
                            (st.st_birthtime, st.st_birthtime_nsec),
                        );
                    }
                    Err(errno) => {
                        tracing::warn!(
                            errno,
                            name = %name.to_string_lossy(),
                            "an acknowledged clone failed to apply"
                        );
                        dest.bind_failed(errno);
                        registry.release_if_unwanted(dest.id());
                    }
                }
                dest.write_applied(Ok(()));
                parent.remove_pending_child(name.to_bytes(), nodeid);
                registry.release_if_unwanted(parent.id());
            }
        };
        let seq = self.apply.push(crate::apply::Job::of(
            crate::apply::Kind::Clone,
            crate::apply::Keys::of(&[
                parent_out,
                nodeid,
                nodeid_in,
                displaced.as_ref().map(|d| d.id()).unwrap_or(0),
            ]),
            0,
            job,
        ));
        phase("clone-us-5-push", t4);
        self.stats.add(
            "apply-push-lock-us",
            crate::apply::PUSH_LOCK_NS.swap(0, std::sync::atomic::Ordering::Relaxed) / 1000,
        );
        self.stats.add(
            "apply-push-waits",
            crate::apply::PUSH_WAITS.swap(0, std::sync::atomic::Ordering::Relaxed),
        );
        self.stats.add(
            "apply-push-wait-us",
            crate::apply::PUSH_WAIT_NS.swap(0, std::sync::atomic::Ordering::Relaxed) / 1000,
        );
        phase("clone-us-total", t0);
        parent.settled_by(seq);
        dest.settled_by(seq);
        // The reply carries the clone's attributes, so the guest can install
        // them on the inode it keeps rather than drop the dentry and look the
        // name up again.
        let entry = self.pending_entry(&parent, &dest, nodeid);
        let mut out = Vec::with_capacity(8 + 8 + 4 + 4 + 88);
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&entry.attr_valid.to_le_bytes());
        out.extend_from_slice(&entry.attr_valid_nsec.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        entry.attr.encode(&mut out);
        Ok(out)
    }

    /// The asynchronous half of CREATE: a fresh name is acknowledged with a
    /// pending inode and the open itself joins the apply queue.
    ///
    /// Only the clean case goes this way — a name the host does not have and
    /// no queued operation has promised. Anything else returns `None` and the
    /// synchronous path decides, exactly as it always has. The probe that
    /// establishes "fresh" is a stat: two microseconds against the forty-seven
    /// the create costs, which is the whole trade.
    fn create_pending(
        &self,
        parent: &std::sync::Arc<Inode>,
        name: &CString,
        flags: u32,
        mode: u32,
    ) -> Result<Option<Vec<u8>>, i32> {
        if parent.pending_child(name.to_bytes()).is_some() {
            // Promised already: to the guest this file exists.
            if flags & LINUX_O_EXCL != 0 {
                return Err(linux::EEXIST);
            }
            // Opening it needs the real file; settle the promise first.
            self.settle_while(parent, |parent| {
                parent.pending_child(name.to_bytes()).is_some()
            });
            return Ok(None);
        }
        // A name promised away is fresh — the unlink is queued ahead of the
        // create this acknowledges, so the order the guest asked for is the
        // order the host applies. So is any name in a directory that is
        // itself still a promise. Otherwise the host answers freshness.
        if !parent.is_pending() && !parent.name_pending_gone(name.to_bytes()) {
            match parent.under_name(name, sys::stat_at) {
                Err(errno) if errno == linux::ENOENT => {}
                _ => return Ok(None),
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let born = (now.as_secs() as i64, now.subsec_nanos() as i64);
        let meta = crate::inode::PendingMeta {
            mode: libc::S_IFREG as u32 | mode,
            born,
            atime: born,
            mtime: born,
        };
        let (nodeid, inode) =
            self.registry
                .insert_pending(parent.dev(), meta, crate::inode::PendingKind::File);
        inode.set_place(parent, name);
        parent.add_pending_child(name.to_bytes(), nodeid);
        let held = Held {
            parent: parent.clone(),
            name: name.clone(),
            flags,
            mode,
            writes: Vec::new(),
            bytes: 0,
            since: std::time::Instant::now(),
            keep: self.modes.clone(),
            network: self.volumes.network(parent.dev()),
        };
        if self.defer_creates {
            self.deferred
                .map
                .lock()
                .expect("held creates poisoned")
                .insert(nodeid, held);
            self.deferred.wake.notify_one();
            let over = {
                let mut order = self.deferred.order.lock().expect("held order poisoned");
                order.push_back(nodeid);
                order.len().saturating_sub(HELD_MAX)
            };
            // The oldest past the cap are queued now, on this thread, which
            // is where the window's backpressure reaches the guest.
            for _ in 0..over {
                let oldest = {
                    let map = self.deferred.map.lock().expect("held creates poisoned");
                    let mut order = self.deferred.order.lock().expect("held order poisoned");
                    while let Some(&front) = order.front()
                        && !map.contains_key(&front)
                    {
                        order.pop_front();
                    }
                    order.pop_front()
                };
                match oldest {
                    Some(old) if old != nodeid => self.materialize_why(old, 9),
                    _ => break,
                }
            }
        } else {
            let seq = self.apply.push(create_job(
                self.registry.clone(),
                self.open_cache.clone(),
                self.park_creates,
                nodeid,
                inode.clone(),
                held,
            ));
            parent.settled_by(seq);
            inode.settled_by(seq);
        }
        let entry = self.pending_entry(parent, &inode, nodeid);
        let mut out = self.entry_reply(&entry);
        let open_flags = self.created_file_flags() | fuse::fopen::LIGHTER_CREATED;
        out.extend_from_slice(&open_reply(0, open_flags));
        Ok(Some(out))
    }

    /// A stat of the inode by whatever names it now: a resident descriptor,
    /// else its parent's descriptor and its name, and only as a last resort
    /// a revival by identity. What the name answers is checked against the
    /// inode's own identity, so a name the Mac has since given to another
    /// file cannot be mistaken for ours.
    fn stat_of(&self, inode: &Inode) -> Result<libc::stat, i32> {
        match inode.locate()? {
            Located::Fd(fd) => sys::stat_fd(fd.raw_fd()),
            Located::At(parent, name) => match sys::stat_at(parent.raw_fd(), &name) {
                Ok(st) if st.st_ino == inode.ino() && st.st_dev as i64 == inode.dev() => Ok(st),
                _ => sys::stat_fd(inode.reference()?.raw_fd()),
            },
        }
    }

    /// A stat of the inode by the cheapest descriptor to hand.
    ///
    /// The open cache holds the descriptor a recent create or write left,
    /// and a file the guest is still working on is almost always in it.
    /// Going through `reference()` instead revives a parked inode by path —
    /// at a full share, transiently, every time — which was seventy
    /// microseconds of every setattr a pnpm install made.
    fn stat_inode(&self, nodeid: u64, inode: &Inode) -> Result<libc::stat, i32> {
        if let Some(file) = self.open_cache.file(nodeid, false) {
            return sys::stat_fd(file.fd.as_raw_fd());
        }
        match self.stat_of(inode) {
            Ok(st) => Ok(st),
            Err(errno) => {
                if self.stats.enabled() {
                    tracing::warn!(
                        errno,
                        nodeid,
                        pending = inode.is_pending(),
                        cancelled = inode.is_cancelled(),
                        forwarded = inode.forwarded().is_some(),
                        dirty = inode.is_dirty(),
                        is_dir = inode.is_dir,
                        "stat_inode: no descriptor"
                    );
                }
                Err(errno)
            }
        }
    }

    /// Lays what a bound inode was promised by queued setattrs over the
    /// attributes the host stat produced.
    /// The attributes of a bound inode: the host's, with what the guest has
    /// been promised laid over them.
    ///
    /// The overlay is read BEFORE the stat, and that order is the whole
    /// correctness of it. A queued write is a promise the host does not show
    /// yet. Read the host first and the promise second, and a job applying
    /// in between has withdrawn the promise while the stat is of the moment
    /// before: a file the guest had written nineteen bytes to, reported
    /// empty, once in a dozen boots. Read first, the promise is either still
    /// there and laid over, or already kept and the stat shows it.
    fn attr_of(&self, nodeid: u64, inode: &Inode) -> Result<Attr, i32> {
        // A queued unlink of one of its names will lower its count, and the
        // host's count is the past until it lands, as GETATTR knows. Read
        // here regardless, a link to it promised after an unlink of it (the
        // same name back, pjdfstest link/03: nlink 3 for two names) answered
        // with both, and the guest kept that count for as long as the reply
        // said it could. Waited for only while such an unlink is queued.
        self.settle_while(inode, |inode| inode.meta_shadowed());
        // A link's promise is added to the host's count, not laid over it as
        // a size is, so a link landing between the two reads was counted
        // twice (pjdfstest link/00 and link/03: three names, nlink 4). The
        // job lands it and withdraws its promise under the inode's link
        // gate, and the two reads are made under it too.
        let gate = inode.link_gate();
        let overlay = inode.overlay();
        let mut attr = self.attr(&self.stat_inode(nodeid, inode)?);
        drop(gate);
        self.overlay_attr(&overlay, &mut attr);
        self.own(inode, None, &mut attr);
        Ok(attr)
    }

    fn overlay_attr(&self, overlay: &crate::inode::Overlay, attr: &mut Attr) {
        attr.nlink += overlay.links;
        if let Some(size) = overlay.size {
            attr.size = attr.size.max(size);
            attr.blocks = attr.size.div_ceil(512);
        }
        if let Some(over) = overlay.attrs {
            if let Some(mode) = over.mode {
                attr.mode = (attr.mode & !0o7777) | (mode & 0o7777);
            }
            if let Some((s, ns)) = over.atime {
                attr.atime = s;
                attr.atimensec = ns as u32;
            }
            if let Some((s, ns)) = over.mtime {
                attr.mtime = s;
                attr.mtimensec = ns as u32;
            }
        }
    }

    /// The entry for a bound inode reached through the overlay — a file a
    /// queued rename has promised to this name. It counts as a lookup, as
    /// any reply naming a nodeid does.
    /// The entry for an inode the guest is promised under a name, pending
    /// or promised by a queued rename or link, counted as the one lookup the
    /// reply is; `None` if it was released before it could be.
    ///
    /// Counted first. A promise kept meanwhile finishes a forget it had put
    /// off and releases an inode no lookup holds, and the stat a promised
    /// file is answered with takes a round trip on a network volume: counted
    /// after it, a lookup of a WAL segment whose rename landed in between
    /// named a nodeid the server had just forgotten, and the guest's writes
    /// to it failed ENOENT (m16, SMB with file ids, 5 to 30 of 100).
    fn answer_promise(
        &self,
        parent: &Inode,
        inode: &std::sync::Arc<Inode>,
        nodeid: u64,
    ) -> Result<Option<EntryOut>, i32> {
        if !self.registry.count_lookup(nodeid) {
            return Ok(None);
        }
        if inode.is_pending() {
            return Ok(Some(self.pending_entry(parent, inode, nodeid)));
        }
        self.promised_entry(parent, inode, nodeid)
            .map(Some)
            .inspect_err(|_| self.registry.forget(nodeid, 1))
    }

    /// The entry a file promised under a name by a queued rename or link
    /// answers with, from the host. Counted by [`Server::answer_promise`].
    fn promised_entry(
        &self,
        parent: &Inode,
        inode: &std::sync::Arc<Inode>,
        nodeid: u64,
    ) -> Result<EntryOut, i32> {
        let attr = self.attr_of(nodeid, inode)?;
        let entry_valid = self
            .policy
            .validity(parent.dev(), parent.ino(), Answer::File);
        let attr_valid = self.policy.attr_validity(inode.dev(), inode.ino());
        Ok(EntryOut {
            nodeid,
            generation: 0,
            entry_valid: entry_valid.as_secs(),
            attr_valid: attr_valid.as_secs(),
            entry_valid_nsec: entry_valid.subsec_nanos(),
            attr_valid_nsec: attr_valid.subsec_nanos(),
            attr,
        })
    }

    /// The entry a pending inode answers with, from what the guest was told.
    fn pending_entry(&self, parent: &Inode, inode: &Inode, nodeid: u64) -> EntryOut {
        let answer = if inode.is_dir {
            Answer::Directory
        } else {
            Answer::File
        };
        let entry_valid = self.policy.validity(parent.dev(), parent.ino(), answer);
        let attr_valid = self.policy.attr_validity(inode.dev(), inode.ino());
        let Some(meta) = inode.pending_meta() else {
            // Bound since the caller looked — its job ran in the gap — and
            // the host answers now. Answering from a default promise here
            // told the guest a directory it had just made was a file, which
            // its kernel reports as EIO on the mkdir: one install in three.
            let attr = self
                .attr_of(nodeid, inode)
                .unwrap_or_else(|_| self.attr(&libc_stat_default(inode)));
            return EntryOut {
                nodeid,
                generation: 0,
                entry_valid: entry_valid.as_secs(),
                attr_valid: attr_valid.as_secs(),
                entry_valid_nsec: entry_valid.subsec_nanos(),
                attr_valid_nsec: attr_valid.subsec_nanos(),
                attr,
            };
        };
        let size = inode.overlay_size(0);
        EntryOut {
            nodeid,
            generation: 0,
            entry_valid: entry_valid.as_secs(),
            attr_valid: attr_valid.as_secs(),
            entry_valid_nsec: entry_valid.subsec_nanos(),
            attr_valid_nsec: attr_valid.subsec_nanos(),
            attr: Attr {
                ino: inode.guest_ino(),
                size,
                blocks: size.div_ceil(512),
                atime: meta.atime.0,
                mtime: meta.mtime.0,
                ctime: meta.born.0,
                atimensec: meta.atime.1 as u32,
                mtimensec: meta.mtime.1 as u32,
                ctimensec: meta.born.1 as u32,
                mode: meta.mode,
                nlink: if inode.is_dir { 2 } else { 1 } + inode.extra_links(),
                uid: 0,
                gid: 0,
                rdev: 0,
                blksize: 4096,
                flags: fuse::attr::LIGHTER_CALLER_UID | fuse::attr::LIGHTER_CALLER_GID,
            },
        }
    }

    fn create(&self, parent: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let parent = self.directory(parent)?;
        let flags = get_u32(body, 0).ok_or(linux::EINVAL)?;
        let mode = get_u32(body, 4).ok_or(linux::EINVAL)?;
        let umask = get_u32(body, 8).unwrap_or(0);
        let (name, _) = get_name(body.get(16..).ok_or(linux::EINVAL)?).ok_or(linux::EINVAL)?;
        let name = self.checked_name(name)?;
        // CREATE creates, whatever the guest put in `flags`. The kernel always
        // sets O_CREAT, but a request that did not would otherwise be answered
        // with ENOENT for a file the operation was supposed to make.
        //
        // O_EXCL first, then the existing file: the guest may have skipped
        // its pre-create LOOKUP (patch 0004), so whether this open CREATED
        // the file has to be a fact we report, not an assumption it makes —
        // and creation is what CREATE is almost always asked for, so the
        // common case stays one syscall. O_NOFOLLOW because a trailing
        // symlink belongs to the guest's VFS: it comes back as ELOOP and the
        // guest walks it itself.
        if self.apply.accepting()
            && let Some(reply) =
                self.create_pending(&parent, &name, flags, mode & 0o7777 & !umask)?
        {
            return Ok(reply);
        }
        self.settle_while(&parent, |parent| parent.is_pending());
        // The synchronous path is about to consult the host about a name
        // whose truth may still be in the queue: a removal of it, or a
        // creation of it. The second matters when two writers race to make
        // the same name — pnpm's store, keyed by content hash, does exactly
        // that from its import threads. Consulting the host past a queued
        // create made the host file first, and the promise then landed on
        // EEXIST, with its acknowledged bytes lost: "an acknowledged create
        // failed to apply", a few times every install on an M1.
        self.settle_while(&parent, |parent| {
            parent.name_pending_gone(name.to_bytes())
                || parent.pending_child(name.to_bytes()).is_some()
        });
        // The descriptor is kept in the open cache, where every later read
        // and write of the inode looks, so it is opened as one of those: not
        // append-mode, since the guest kernel supplies an append's offset as
        // it does under any other open, and read-write when this call makes
        // the file, as `create_job` opens it and for its reason.
        let flags = flags & !LINUX_O_APPEND;
        let creating = if flags & 0o3 == 1 {
            (flags & !0o3) | 2
        } else {
            flags
        };
        let (fd, created) = parent.under(|dir, prefix| {
            let dir = dir.raw_fd();
            let at = &crate::inode::join(prefix, &name);
            let mut created = true;
            let mut attempt = 0;
            let fd = loop {
                match sys::openat_path(
                    dir,
                    at,
                    creating | LINUX_O_CREAT | LINUX_O_EXCL | LINUX_O_NOFOLLOW,
                    servable(mode & 0o7777 & !umask, false),
                ) {
                    Ok(fd) => break fd,
                    Err(e) if e == linux::EEXIST && flags & LINUX_O_EXCL == 0 => {}
                    Err(e) => return Err(e),
                }
                match sys::openat_path(dir, at, (flags & !LINUX_O_CREAT) | LINUX_O_NOFOLLOW, 0) {
                    Ok(fd) => {
                        created = false;
                        break fd;
                    }
                    // Unlinked between the two opens: go create it after all,
                    // once, so a delete storm cannot pin us here.
                    Err(e) if e == linux::ENOENT && attempt == 0 => attempt = 1,
                    Err(e) => return Err(e),
                }
            };
            Ok((fd, created))
        })?;
        // Everything below avoids re-resolving a path we are already holding
        // open. A package install creates tens of thousands of files, and the
        // naive version costs two `openat`s and a path-based `stat` for each:
        // `fstat` on the descriptor we have, and `dup` rather than a second
        // `openat` for the metadata reference.
        let st = sys::stat_fd(fd.as_raw_fd())?;
        // Linux refuses O_CREAT on an existing directory outright; macOS
        // happily opens it read-only, and the guest may not have looked
        // before asking (patch 0004).
        if st.st_mode & 0o170000 == 0o040000 {
            return Err(linux::EISDIR);
        }
        let mut entry =
            self.entry_with_reference(&parent, st, self.apply.applied(), || sys::dup(&fd))?;
        if created {
            self.keep_made(&parent, &mut entry, mode & 0o7777 & !umask);
        }
        // No handle: the guest never sends RELEASE for a file it CREATEd once
        // OPEN has answered ENOSYS (6.18 `fuse_file_put` ends the release
        // locally under `no_open`), so a descriptor named by `fh` would be
        // held until the share closed — one per create, until the process
        // ran out (issue #46).
        let access = if created { creating } else { flags } & 0o3;
        let remote = self.registry.remote(parent.dev());
        self.open_cache.put_file(
            entry.nodeid,
            Arc::new(OpenFile {
                fd,
                readable: access != 1,
                writable: access != 0,
            }),
            remote,
        );
        let mut out = self.entry_reply(&entry);
        let mut open_flags = self.created_file_flags();
        if created {
            open_flags |= fuse::fopen::LIGHTER_CREATED;
        }
        out.extend_from_slice(&open_reply(0, open_flags));
        Ok(out)
    }

    fn read(&self, nodeid: u64, body: &[u8], capacity: usize) -> Result<Reply, i32> {
        let offset = get_u64(body, 8).ok_or(linux::EINVAL)?;
        let size = get_u32(body, 16).ok_or(linux::EINVAL)? as usize;
        // Reads never lie: bytes this file was promised must be in it first —
        // and a pending file must exist at all.
        let inode = self.inode(nodeid)?;
        self.settle_while(&inode, |inode| inode.is_dirty() || inode.is_pending());
        if let Some(errno) = inode.take_write_error() {
            return Err(errno);
        }
        let file = self.file_for(nodeid, false)?;
        // The guest sized the reply chain; never promise more than it can hold.
        let len = size.min(capacity.saturating_sub(fuse::OUT_HEADER_LEN));
        Ok(Reply::File { file, offset, len })
    }

    fn write(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let offset = get_u64(body, 8).ok_or(linux::EINVAL)?;
        let size = get_u32(body, 16).ok_or(linux::EINVAL)? as usize;
        let data = body.get(40..40 + size).ok_or(linux::EINVAL)?;
        let inode = self.inode(nodeid)?;
        // A failure parked by an earlier acknowledged write surfaces on the
        // next one, so a writer learns within one operation, not at fsync.
        if let Some(errno) = inode.take_write_error() {
            return Err(errno);
        }
        // A write to a pending file cannot open a descriptor yet; the job
        // resolves one at apply time, after the create it is ordered behind.
        if inode.is_pending() && self.apply.accepting() {
            // A write to a file whose create is still held is held with
            // it, within the caps: one job makes the file with its bytes
            // in it, under whatever name it has by then.
            let absorbed = {
                let mut held = self.deferred.map.lock().expect("held creates poisoned");
                match held.get_mut(&nodeid) {
                    Some(held)
                        if held.bytes + size <= HELD_FILE_CAP
                            && self.deferred.bytes.load(Ordering::Relaxed) + size
                                <= HELD_TOTAL_CAP =>
                    {
                        held.writes.push((offset, data.to_vec()));
                        held.bytes += size;
                        self.deferred.bytes.fetch_add(size, Ordering::Relaxed);
                        true
                    }
                    _ => false,
                }
            };
            if absorbed {
                inode.write_acked(offset + size as u64);
                // A write moves the modification time, as it will on the
                // Mac: a time promised before this write is void, one
                // promised after it stands.
                inode.note_write_time();
                let mut out = Vec::with_capacity(8);
                out.extend_from_slice(&(size as u32).to_le_bytes());
                out.extend_from_slice(&0u32.to_le_bytes());
                return Ok(out);
            }
            self.materialize_why(nodeid, 3);
            inode.write_acked(offset + size as u64);
            let data = data.to_vec();
            let job = {
                let inode = inode.clone();
                let open_cache = self.open_cache.clone();
                move || {
                    let result = (|| {
                        // The create that precedes this in the queue put the
                        // open descriptor in the cache; it survives unlink,
                        // which a path reopen does not.
                        let fd: std::sync::Arc<OpenFile>;
                        let raw = if let Some(cached) = open_cache.file(nodeid, true) {
                            fd = cached;
                            fd.fd.as_raw_fd()
                        } else {
                            fd = std::sync::Arc::new(OpenFile {
                                fd: open_inode(&inode, 2)?,
                                readable: true,
                                writable: true,
                            });
                            fd.fd.as_raw_fd()
                        };
                        let _hold = &fd;
                        let mut at = 0usize;
                        while at < data.len() {
                            match sys::write_at(raw, &data[at..], offset + at as u64) {
                                Ok(0) => return Err(linux::EIO),
                                Ok(n) => at += n,
                                Err(errno) => return Err(errno),
                            }
                        }
                        Ok(())
                    })();
                    inode.write_applied(result);
                }
            };
            let seq = self.apply.push(crate::apply::Job::of(
                crate::apply::Kind::Write,
                crate::apply::Keys::of(&[nodeid]),
                size,
                job,
            ));
            inode.settled_by(seq);
            inode.note_write(seq);
            let mut out = Vec::with_capacity(8);
            out.extend_from_slice(&(size as u32).to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            return Ok(out);
        }
        // The queue is refusing work (full disk, retired); the file must
        // exist before a synchronous write can reach it.
        self.settle_while(&inode, |inode| inode.is_pending());
        let file = self.file_for(nodeid, true)?;
        let written = if self.apply.accepting() {
            // Acknowledged now, applied in order on the queue. The guest's
            // own kernel keeps the pages it just wrote, reads on this inode
            // drain first, and lookup answers with the overlay size — so
            // nothing can observe the gap except as latency it no longer
            // pays.
            inode.write_acked(offset + data.len() as u64);
            let data = data.to_vec();
            let job = {
                let file = file.clone();
                let inode = inode.clone();
                move || {
                    let mut at = 0usize;
                    let mut result = Ok(());
                    while at < data.len() {
                        match sys::write_at(file.fd.as_raw_fd(), &data[at..], offset + at as u64) {
                            Ok(0) => {
                                result = Err(linux::EIO);
                                break;
                            }
                            Ok(n) => at += n,
                            Err(errno) => {
                                result = Err(errno);
                                break;
                            }
                        }
                    }
                    inode.write_applied(result);
                }
            };
            let seq = self.apply.push(crate::apply::Job::of(
                crate::apply::Kind::Write,
                crate::apply::Keys::of(&[nodeid]),
                size,
                job,
            ));
            inode.settled_by(seq);
            inode.note_write(seq);
            size
        } else {
            sys::write_at(file.fd.as_raw_fd(), data, offset)?
        };
        let mut out = Vec::with_capacity(8);
        out.extend_from_slice(&(written as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        Ok(out)
    }

    fn fsync(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let datasync = get_u32(body, 8).unwrap_or(0) & 1 != 0;
        // A directory's own sync is a settling point for the names inside
        // it: entries reach the host when their queued operations apply, so
        // apply them.
        if let Ok(inode) = self.inode(nodeid)
            && inode.is_dir
        {
            self.settle_while(&inode, |inode| inode.listing_shadowed());
            return Ok(Vec::new());
        }
        // Durability is never claimed early: everything acknowledged reaches
        // the file before the sync, and a parked failure surfaces here rather
        // than being flushed into silence.
        let inode = self.inode(nodeid)?;
        self.settle_while(&inode, |inode| inode.is_dirty() || inode.is_pending());
        if let Some(errno) = inode.take_write_error() {
            return Err(errno);
        }
        let file = self.file_for(nodeid, false)?;
        sys::fsync(file.fd.as_raw_fd(), datasync)?;
        Ok(Vec::new())
    }

    fn statfs(&self) -> Result<Vec<u8>, i32> {
        self.apply.drain();
        let st = sys::statfs(&self.root)?;
        let mut out = Vec::with_capacity(80);
        out.extend_from_slice(&st.f_blocks.to_le_bytes());
        out.extend_from_slice(&st.f_bfree.to_le_bytes());
        out.extend_from_slice(&st.f_bavail.to_le_bytes());
        out.extend_from_slice(&st.f_files.to_le_bytes());
        out.extend_from_slice(&st.f_ffree.to_le_bytes());
        out.extend_from_slice(&st.f_bsize.to_le_bytes());
        out.extend_from_slice(&(NAME_MAX as u32).to_le_bytes());
        out.extend_from_slice(&st.f_bsize.to_le_bytes()); // frsize
        out.resize(80, 0);
        Ok(out)
    }

    fn readdir(
        &self,
        nodeid: u64,
        body: &[u8],
        capacity: usize,
        plus: bool,
    ) -> Result<Vec<u8>, i32> {
        let offset = get_u64(body, 8).ok_or(linux::EINVAL)? as usize;
        let size = get_u32(body, 16).ok_or(linux::EINVAL)? as usize;
        let budget = size.min(capacity.saturating_sub(fuse::OUT_HEADER_LEN));

        let open = self.dir_for(nodeid)?;
        let mut entries = open.entries.lock().expect("directory listing poisoned");
        let parent = self.directory(nodeid)?;
        // A caller starting from the beginning is asking for a fresh view;
        // anyone resuming gets the list the first page came from, so the
        // offsets they were given still mean what they meant.
        if offset == 0 || entries.is_empty() {
            // The host listing cannot show a file that is still a promise,
            // nor stop showing one promised away — so the overlay is merged
            // in rather than waited for. Waiting was a hundred and forty
            // microseconds per listing, sixteen thousand times a pnpm
            // install, on a queue that was busy precisely because of it.
            //
            // The overlay is read BEFORE the host is listed. A job applies
            // its host change first and withdraws its promise second, so a
            // promise read first is in one view or the other, and a
            // promise read second can be in neither: two files of two
            // thousand went missing from a listing that way.
            let gone = parent.pending_gone_snapshot();
            let promised = parent.pending_children_snapshot();
            let mut listed = if parent.is_pending() {
                // Nothing on the host yet: the dots, and the promises below.
                [b".".as_slice(), b"..".as_slice()]
                    .into_iter()
                    .map(|name| sys::DirEntry {
                        ino: parent.guest_ino(),
                        kind: 4,
                        name: name.to_vec(),
                        next_offset: 0,
                    })
                    .collect()
            } else {
                self.list(nodeid)?
            };
            // A file deleted while open stays on an SMB share as
            // `.smbdelete…` until its last close ([`await_smb_deletes`]). It
            // is gone, as an unlinked file is gone from its directory on
            // Linux: listed, Postgres's initdb tried to fsync one and failed
            // when it went.
            if self.volumes.network(parent.dev()) {
                listed.retain(|entry| !entry.name.starts_with(b".smbdelete"));
            }
            if !gone.is_empty() || !promised.is_empty() {
                if self.debug_listing {
                    let dropped: Vec<String> = listed
                        .iter()
                        .filter(|entry| gone.contains(&entry.name))
                        .map(|entry| String::from_utf8_lossy(&entry.name).into_owned())
                        .collect();
                    tracing::warn!(
                        nodeid,
                        host = listed.len(),
                        promised = promised.len(),
                        gone = gone.len(),
                        dropped = ?dropped,
                        queued = self.apply.depth(),
                        "LISTING with an overlay"
                    );
                }
                listed.retain(|entry| !gone.contains(&entry.name));
                for (name, id) in promised {
                    let Some(inode) = self.registry.get(id) else {
                        continue;
                    };
                    let kind = if inode.is_dir {
                        4
                    } else if inode.is_symlink {
                        10
                    } else {
                        8
                    };
                    match listed.iter_mut().find(|entry| entry.name == name) {
                        // A name the host already has, promised to a new
                        // inode (a clone or rename over it): the promise wins.
                        Some(entry) => {
                            entry.ino = inode.guest_ino();
                            entry.kind = kind;
                        }
                        None => listed.push(sys::DirEntry {
                            ino: inode.guest_ino(),
                            kind,
                            name,
                            next_offset: 0,
                        }),
                    }
                }
            }
            *entries = listed;
            open.complete.store(false, Ordering::Relaxed);
        }

        let mut out = Vec::new();
        let mut reached_end = true;
        for (index, entry) in entries.iter().enumerate().skip(offset) {
            let next = index as u64 + 1;
            if plus {
                // A READDIRPLUS record is an entry followed by a dirent, and
                // the entry has to be built before its size is known, so the
                // budget is checked against the pair up front.
                if out.len() + fuse::ENTRY_OUT_LEN + fuse::dirent_len(entry.name.len()) > budget {
                    reached_end = false;
                    break;
                }
                // "." and ".." carry nodeid 0, which the kernel reads as "no
                // entry to instantiate". Looking them up instead would take a
                // lookup reference on every directory a walk passes through,
                // and nothing would ever forget them.
                let looked_up = if entry.name == b"." || entry.name == b".." {
                    None
                } else if let Some(id) = parent.pending_child(&entry.name)
                    && let Some(inode) = self.registry.get(id)
                    && let Ok(Some(found)) = self.answer_promise(&parent, &inode, id)
                {
                    // Promised here: answered from the promise, and counted
                    // as the lookup the kernel takes it for.
                    Some(found)
                } else {
                    self.checked_name(&entry.name)
                        .and_then(|name| self.entry(&parent, &name))
                        .ok()
                };
                match looked_up {
                    Some(found) => found.encode(&mut out),
                    // A file that vanished between the listing and the lookup
                    // is ordinary. A zeroed entry names nothing, and the guest
                    // treats the record as a plain dirent.
                    None => out.resize(out.len() + fuse::ENTRY_OUT_LEN, 0),
                }
            }
            if !fuse::push_dirent(&mut out, budget, entry.ino, next, entry.kind, &entry.name) {
                // Only reachable in the plain READDIR case; the READDIRPLUS
                // path checked the whole record above.
                reached_end = false;
                break;
            }
        }
        if reached_end {
            open.complete.store(true, Ordering::Relaxed);
        }
        Ok(out)
    }

    /// Makes this share answer for Rosetta.
    ///
    /// Rosetta for Linux will only run inside a machine whose file server
    /// answers a handful of ioctls on the `rosetta` binary itself: two of
    /// them (`0x22`, `0x25`) with a 69-byte constant, one (`0x23`) with 128
    /// zero bytes, one (`0x24`) with plain success. The constant is Apple's
    /// and is not in this program: `key` is read out of the user's own
    /// installed Rosetta by the caller. Only the binary's inode is answered,
    /// which is also what Apple's own server does; every other file on the
    /// share gets ENOTTY as before.
    pub fn serve_rosetta(&mut self, key: Vec<u8>) -> std::io::Result<()> {
        let meta = std::fs::metadata(self.root.join("rosetta"))?;
        use std::os::unix::fs::MetadataExt;
        self.rosetta = Some(Rosetta {
            dev: meta.dev() as i64,
            ino: meta.ino(),
            key,
        });
        Ok(())
    }

    fn ioctl(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let Some(rosetta) = &self.rosetta else {
            return Err(linux::ENOTTY);
        };
        // fuse_ioctl_in: fh, flags, cmd, arg, in_size, out_size.
        let cmd = get_u32(body, 12).ok_or(linux::EINVAL)?;
        let out_size = get_u32(body, 28).ok_or(linux::EINVAL)? as usize;
        let inode = self.inode(nodeid)?;
        if inode.dev() != rosetta.dev || inode.ino() != rosetta.ino {
            return Err(linux::ENOTTY);
        }
        // Type 'a' (0x61) is Rosetta's; the low byte is the command.
        if (cmd >> 8) & 0xff != 0x61 {
            return Err(linux::ENOTTY);
        }
        let out: Vec<u8> = match cmd & 0xff {
            0x22 | 0x25 => rosetta.key.clone(),
            0x23 => vec![0; 128],
            0x24 => Vec::new(),
            _ => return Err(linux::ENOTTY),
        };
        if out.len() != out_size {
            return Err(linux::EINVAL);
        }
        // fuse_ioctl_out: result, flags, in_iovs, out_iovs, then the data.
        // Result 1, because that is what Apple's server returns and what the
        // binary was observed to accept.
        let mut reply = Vec::with_capacity(16 + out.len());
        reply.extend_from_slice(&1i32.to_le_bytes());
        reply.extend_from_slice(&[0u8; 12]);
        reply.extend_from_slice(&out);
        Ok(reply)
    }

    fn access(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let mask = get_u32(body, 0).ok_or(linux::EINVAL)?;
        let inode = self.inode(nodeid)?;
        let path = self.path(&inode)?;
        sys::access(&path, mask)?;
        Ok(Vec::new())
    }

    fn lseek(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let offset = get_u64(body, 8).ok_or(linux::EINVAL)?;
        let whence = get_u32(body, 16).ok_or(linux::EINVAL)?;
        // The end, and where data and holes are, as the guest wrote them.
        let inode = self.inode(nodeid)?;
        self.settle_while(&inode, |inode| inode.is_dirty() || inode.is_pending());
        let file = self.file_for(nodeid, false)?;
        let at = sys::seek(file.fd.as_raw_fd(), offset, whence)?;
        Ok(at.to_le_bytes().to_vec())
    }

    fn fallocate(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let offset = get_u64(body, 8).ok_or(linux::EINVAL)?;
        let length = get_u64(body, 16).ok_or(linux::EINVAL)?;
        let mode = get_u32(body, 24).ok_or(linux::EINVAL)?;
        // As a truncate: the file must exist (issue #69, a preallocation
        // straight after the create) and be as the guest wrote it.
        let inode = self.inode(nodeid)?;
        self.settle_while(&inode, |inode| {
            inode.is_dirty() || inode.is_pending() || inode.has_pending_attrs()
        });
        let file = self.file_for(nodeid, true)?;
        sys::fallocate(file.fd.as_raw_fd(), mode, offset, length)?;
        Ok(Vec::new())
    }

    // --- extended attributes ------------------------------------------------

    fn getxattr(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let size = get_u32(body, 0).ok_or(linux::EINVAL)? as usize;
        let (name, _) = get_name(body.get(8..).ok_or(linux::EINVAL)?).ok_or(linux::EINVAL)?;
        if is_linux_only_namespace(name) || crate::ownership::is_ours(name) {
            return Err(linux::ENODATA);
        }
        let name = CString::new(name).map_err(|_| linux::EINVAL)?;
        let inode = self.inode(nodeid)?;
        let path = self.path(&inode)?;
        if size == 0 {
            let len = sys::get_xattr(&path, &name, &mut [])?;
            return Ok(size_reply(len));
        }
        let mut buf = vec![0u8; size];
        let len = sys::get_xattr(&path, &name, &mut buf)?;
        buf.truncate(len);
        Ok(buf)
    }

    fn setxattr(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        // Eight bytes, not sixteen: the longer `fuse_setxattr_in` only appears
        // when FUSE_SETXATTR_EXT was negotiated, and INIT never offers it.
        let size = get_u32(body, 0).ok_or(linux::EINVAL)? as usize;
        let flags = get_u32(body, 4).ok_or(linux::EINVAL)?;
        let (name, rest) = get_name(body.get(8..).ok_or(linux::EINVAL)?).ok_or(linux::EINVAL)?;
        let value = rest.get(..size).ok_or(linux::EINVAL)?;
        if crate::ownership::is_ours(name) {
            return Err(linux::EPERM);
        }
        let name = CString::new(name).map_err(|_| linux::EINVAL)?;
        let inode = self.inode(nodeid)?;
        let path = self.path(&inode)?;
        sys::set_xattr(&path, &name, value, flags)?;
        Ok(Vec::new())
    }

    fn listxattr(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let size = get_u32(body, 0).ok_or(linux::EINVAL)? as usize;
        let inode = self.inode(nodeid)?;
        let path = self.path(&inode)?;
        // Read whole and filtered, so that the size the guest is told is the
        // size of what it will get. One syscall for almost every file: `cp -a`
        // lists each one it copies.
        let mut all = vec![0u8; 4096];
        let len = match sys::list_xattr(&path, &mut all) {
            Err(errno) if errno == linux::ERANGE => {
                all = vec![0u8; sys::list_xattr(&path, &mut [])?];
                sys::list_xattr(&path, &mut all)?
            }
            other => other?,
        };
        all.truncate(len);
        let mut names = Vec::with_capacity(all.len());
        for name in all.split_inclusive(|&b| b == 0) {
            let bare = name.strip_suffix(&[0]).unwrap_or(name);
            if !is_hidden_from_listing(bare) {
                names.extend_from_slice(name);
            }
        }
        if size == 0 {
            return Ok(size_reply(names.len()));
        }
        if names.len() > size {
            return Err(linux::ERANGE);
        }
        Ok(names)
    }

    fn removexattr(&self, nodeid: u64, body: &[u8]) -> Result<Vec<u8>, i32> {
        let (name, _) = get_name(body).ok_or(linux::EINVAL)?;
        if crate::ownership::is_ours(name) {
            return Err(linux::ENODATA);
        }
        let name = CString::new(name).map_err(|_| linux::EINVAL)?;
        let inode = self.inode(nodeid)?;
        let path = self.path(&inode)?;
        sys::remove_xattr(&path, &name)?;
        Ok(Vec::new())
    }
}

/// Whether an extended attribute is one only Linux has.
///
/// `security.capability` is asked for on every `execve` and, without
/// `FUSE_HANDLE_KILLPRIV`, on every write; `system.posix_acl_*` is asked for on
/// every permission check. None of them can exist on a Mac, and answering from
/// here rather than from a syscall removed about one request in nine from a
/// package install. `user.*` and `trusted.*` still go to the filesystem, so an
/// attribute someone actually set still works.
fn is_linux_only_namespace(name: &[u8]) -> bool {
    name.starts_with(b"security.") || name.starts_with(b"system.posix_acl_")
}

/// Whether a container's listing leaves an attribute out: our own, and the
/// ones macOS keeps for itself (`com.apple.provenance` is on every file this
/// process writes). Neither means anything to a Linux program, and listing
/// them turned every file `cp -a` copied into a read of the attribute and a
/// write of it onto the copy, for nothing. Asked for by name, macOS's are
/// still served.
fn is_hidden_from_listing(name: &[u8]) -> bool {
    crate::ownership::is_ours(name) || name.starts_with(b"com.apple.")
}

/// Mixes a device and inode number into one that cannot collide with either.
fn mix(dev: u64, ino: u64) -> u64 {
    // 64-bit FNV-1a over the two, which spreads well enough that a share
    // spanning a handful of mounts will not produce a duplicate.
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in dev.to_le_bytes().iter().chain(ino.to_le_bytes().iter()) {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    hash
}

fn open_reply(fh: u64, open_flags: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(16);
    out.extend_from_slice(&fh.to_le_bytes());
    out.extend_from_slice(&open_flags.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

fn size_reply(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(8);
    out.extend_from_slice(&(len as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

fn out_header(len: usize, error: i32, unique: u64) -> [u8; fuse::OUT_HEADER_LEN] {
    let mut out = [0u8; fuse::OUT_HEADER_LEN];
    out[..4].copy_from_slice(&(len as u32).to_le_bytes());
    out[4..8].copy_from_slice(&error.to_le_bytes());
    out[8..].copy_from_slice(&unique.to_le_bytes());
    out
}

/// An error in place of a reply whose header is already written.
fn rewrite_error(sink: &mut dyn Sink, unique: u64, code: i32) -> usize {
    match sink.rewrite_head(&out_header(fuse::OUT_HEADER_LEN, -code, unique)) {
        Ok(()) => fuse::OUT_HEADER_LEN,
        Err(SinkFull) => 0,
    }
}

fn write_error(sink: &mut dyn Sink, unique: u64, code: i32) -> usize {
    if sink.capacity() < fuse::OUT_HEADER_LEN {
        return 0;
    }
    if sink
        .write(&out_header(fuse::OUT_HEADER_LEN, -code, unique))
        .is_err()
    {
        return 0;
    }
    fuse::OUT_HEADER_LEN
}

impl Drop for Server {
    fn drop(&mut self) {
        self.settler_stop.store(true, Ordering::Relaxed);
        // Under the map's lock, so the settler is either before its check of
        // the flag or already waiting: a notify between the two is lost.
        {
            let _map = self.deferred.map.lock().expect("held creates poisoned");
            self.deferred.wake.notify_all();
        }
        if let Some(handle) = self.settler.lock().expect("settler poisoned").take() {
            let _ = handle.join();
        }
        // Every promise is kept before the queue behind it is drained.
        self.materialize_all();
    }
}

#[cfg(test)]
mod volfs_tests {
    use super::*;

    /// A request is served on the vCPU only when its volume is known to be
    /// this Mac's: the share's own disk from the start, anything else once
    /// a worker has looked (a NAS that hung froze guest CPUs for 40 s), and
    /// not in a directory a network volume is mounted in.
    #[test]
    fn only_a_request_on_a_known_local_volume_may_be_served_inline() {
        // Its own directory: the mount pretended below is process-wide.
        let dir = tempfile_dir().join("mounted-in");
        std::fs::create_dir_all(&dir).unwrap();
        let server = Server::new(&dir).unwrap();
        let request = |nodeid: u64| {
            let mut r = vec![0u8; crate::fuse::IN_HEADER_LEN];
            r[0..4].copy_from_slice(&(crate::fuse::IN_HEADER_LEN as u32).to_le_bytes());
            r[16..24].copy_from_slice(&nodeid.to_le_bytes());
            r
        };
        assert!(
            !server.may_block(&request(1)),
            "the share's root is on this Mac"
        );
        assert!(
            server.may_block(&request(424_242)),
            "an inode not known is not assumed local"
        );
        assert!(
            server.may_block(&[0u8; 4]),
            "nor is a request too short to name one"
        );
        let root = server.registry.get(1).unwrap();
        crate::mounts::tests::PRETENDED
            .lock()
            .unwrap()
            .push((root.dev(), root.ino()));
        assert!(
            server.may_block(&request(1)),
            "nor a directory a network volume is mounted in: a lookup there waits on its server"
        );
    }

    /// A FORGET is served on the vCPU only when every inode it names is on
    /// this Mac: the last forget of a file closes its descriptors, and on a
    /// network volume a close waits on the server. An INTERRUPT touches no
    /// volume at all.
    #[test]
    fn a_forget_is_served_inline_only_when_all_it_names_is_local() {
        let dir = tempfile_dir();
        let server = Server::new(&dir).unwrap();
        let request = |opcode: u32, nodeid: u64, body: &[u8]| {
            let len = crate::fuse::IN_HEADER_LEN + body.len();
            let mut r = vec![0u8; crate::fuse::IN_HEADER_LEN];
            r[0..4].copy_from_slice(&(len as u32).to_le_bytes());
            r[4..8].copy_from_slice(&opcode.to_le_bytes());
            r[16..24].copy_from_slice(&nodeid.to_le_bytes());
            r.extend_from_slice(body);
            r
        };
        let batch = |nodeids: &[u64]| {
            let mut body = Vec::new();
            body.extend_from_slice(&(nodeids.len() as u32).to_le_bytes());
            body.extend_from_slice(&0u32.to_le_bytes());
            for nodeid in nodeids {
                body.extend_from_slice(&nodeid.to_le_bytes());
                body.extend_from_slice(&1u64.to_le_bytes());
            }
            body
        };
        assert!(!server.may_block(&request(op::FORGET, 1, &1u64.to_le_bytes())));
        assert!(server.may_block(&request(op::FORGET, 424_242, &1u64.to_le_bytes())));
        assert!(!server.may_block(&request(op::BATCH_FORGET, 0, &batch(&[1, 1]))));
        assert!(
            server.may_block(&request(op::BATCH_FORGET, 0, &batch(&[1, 424_242]))),
            "one inode not known to be local sends the batch to a worker"
        );
        assert!(!server.may_block(&request(op::INTERRUPT, 0, &[0u8; 8])));
    }

    /// A batch of open notices names the root in its header and opens the
    /// files in its body: it is served inline only when all of them are
    /// local.
    #[test]
    fn open_notices_are_served_inline_only_when_all_they_name_is_local() {
        let dir = tempfile_dir();
        let server = Server::new(&dir).unwrap();
        let notices = |nodeids: &[u64]| {
            let mut r = vec![0u8; crate::fuse::IN_HEADER_LEN];
            for nodeid in nodeids {
                r.extend_from_slice(&nodeid.to_le_bytes());
                r.extend_from_slice(&1i64.to_le_bytes());
            }
            let len = r.len() as u32;
            r[0..4].copy_from_slice(&len.to_le_bytes());
            r[4..8].copy_from_slice(&op::LIGHTER_NOTICES.to_le_bytes());
            r[16..24].copy_from_slice(&1u64.to_le_bytes());
            r
        };
        assert!(!server.may_block(&notices(&[1])));
        assert!(
            server.may_block(&notices(&[1, 424_242])),
            "a file not known to be local sends the batch to a worker"
        );
    }

    /// A record the server will not overwrite is removed and made again; any
    /// other failure is the write's own.
    #[test]
    fn a_record_the_server_will_not_overwrite_is_made_again() {
        let calls = std::cell::RefCell::new(Vec::new());
        let refusing_once = std::cell::Cell::new(true);
        let made = set_ours(
            || {
                calls.borrow_mut().push("set");
                if refusing_once.replace(false) {
                    Err(linux::EACCES)
                } else {
                    Ok(())
                }
            },
            || {
                calls.borrow_mut().push("remove");
                Ok(())
            },
        );
        assert_eq!(made, Ok(()));
        assert_eq!(*calls.borrow(), ["set", "remove", "set"]);

        assert_eq!(
            set_ours(|| Err(linux::EACCES), || Err(linux::EACCES)),
            Err(linux::EACCES),
            "nothing to remove: the refusal stands"
        );
        assert_eq!(
            set_ours(|| Err(linux::ENOENT), || panic!("not asked")),
            Err(linux::ENOENT)
        );
    }

    #[test]
    fn a_volume_is_learned_and_forgotten() {
        let volumes = Volumes::default();
        let disk = std::fs::File::open(std::env::temp_dir()).unwrap();
        let dev = sys::stat_fd(disk.as_raw_fd()).unwrap().st_dev as i64;
        assert_eq!(volumes.known(dev), None);
        let registry = Registry::new(
            std::os::fd::OwnedFd::from(std::fs::File::open(std::env::temp_dir()).unwrap()),
            dev,
            0,
        );
        volumes.learn(dev, disk.as_raw_fd(), &registry);
        assert_eq!(
            volumes.known(dev),
            Some(Volume {
                local: true,
                permissions: true
            }),
            "the Mac's own disk is local, and keeps permissions"
        );
        volumes.forget(dev);
        assert_eq!(
            volumes.known(dev),
            None,
            "an ejected volume's number is reused"
        );
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("lighter-fs-local-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Each volume answers for itself: the Mac's own disk names a file by
    /// identity, and one without `/.vol` (devfs here; exFAT, FAT and SMB in
    /// life) by its path, which is the only name that exists for it (#53).
    #[test]
    fn a_volume_without_identity_paths_is_named_by_path() {
        let volfs = Volfs::default();
        let disk = std::fs::File::open(std::env::temp_dir()).unwrap();
        let named = volfs.path_of(disk.as_raw_fd()).unwrap();
        assert!(named.starts_with("/.vol/"), "{}", named.display());
        let dev = std::fs::File::open("/dev/null").unwrap();
        assert_eq!(
            volfs.path_of(dev.as_raw_fd()).unwrap(),
            Path::new("/dev/null")
        );
    }
}
