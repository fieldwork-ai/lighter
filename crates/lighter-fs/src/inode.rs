//! What a `nodeid` and a `fh` mean on this side of the wire.
//!
//! The guest addresses files by two opaque 64-bit numbers it never
//! interprets: a `nodeid` naming an inode, and an `fh` naming an open handle.
//! This module is the only place either is minted or resolved.
//!
//! # Why an inode is a descriptor and not a path
//!
//! A remembered path is wrong the instant anything renames it, and "anything"
//! includes a `git checkout` on the host moving a directory the guest has open.
//! Holding a descriptor per inode makes the identity survive that: the
//! descriptor follows the file, not the name. It is also what makes
//! unlink-while-open behave — an inode with no remaining links still has a live
//! descriptor, so the guest's open file keeps working exactly as it would on a
//! local filesystem.
//!
//! # Lookup counts
//!
//! FUSE is explicit that the kernel owns the lifetime: every reply that carries
//! a `nodeid` increments a count the guest later decrements with FORGET, and
//! the server may only drop an inode when the count reaches zero. Getting this
//! wrong in the generous direction leaks descriptors until the process hits its
//! limit; getting it wrong in the other direction hands the guest a `nodeid`
//! that resolves to nothing, which surfaces as random `ESTALE` under load.

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

/// The `nodeid` of a mount's root. Fixed by the protocol.
pub const ROOT_ID: u64 = 1;

/// One file, as long as the guest remembers it.
/// Where a parked inode can be found again, and how to be sure it is still
/// the same file.
#[derive(Clone)]
struct Parked {
    path: PathBuf,
    /// `(st_birthtime, st_birthtime_nsec)` at the moment of parking.
    birthtime: (i64, i64),
}

/// The name the guest last reached an inode by: its parent and the entry
/// under it.
///
/// This is what lets a parked inode be operated on without reviving it.
/// Every operation a regular file needs has an `*at` form that takes a
/// directory descriptor and a name, and the parent's descriptor is the one
/// the share keeps resident by preference. A parked file then costs the same
/// one syscall as a resident one, where reviving it by absolute path cost an
/// `open`, a `stat` and a `close` per operation — the whole of the difference
/// between an install on a stock Mac, whose ten-thousand-descriptor ceiling
/// parks most of a package tree, and one on a machine whose limit was raised.
///
/// A hint, never an identity: whether `name` under `parent` is still this
/// file is checked against `(dev, ino)` on every use, and a mismatch falls
/// back to the reopen by identity that parking always relied on.
struct Place {
    parent: Weak<Inode>,
    /// The parent's nodeid, so an unchanged place is recognized without
    /// touching the parent's reference counts — on the hottest path in the
    /// server, under every thread of an install at once.
    parent_id: u64,
    name: std::ffi::CString,
}

/// Where an operation on an inode should be directed.
pub enum Located {
    /// A resident descriptor: use the `f*` form.
    Fd(Reference),
    /// The parent's descriptor and the name under it: use the `*at` form,
    /// and check the identity of what answers.
    At(Reference, std::ffi::CString),
}

/// The bit that marks an inode number as provisional: held by a pending
/// create until the real number exists. High enough that no filesystem's real
/// numbers reach it. The guest is told [`Inode::guest_ino`] instead.
pub const PROVISIONAL_INO: u64 = 1 << 62;

/// The bit the guest sees in its place. Above the numbers a Mac's volume
/// reaches, and below 2^53, past which a program that holds a number as a
/// double (Node's `fs.stat`) takes neighbouring files for one.
const TEMPORARY_INO: u64 = 1 << 52;

/// Whether the guest has this file open, as its notices say (guest patch
/// 0057), and the descriptor held for it while it does.
#[derive(Default)]
pub struct OpenPin {
    /// Opens minus closes. A batch can carry a close the server sees before
    /// the open it ends; the count is right once both have arrived.
    pub count: i64,
    pub file: Option<Arc<OpenFile>>,
}

pub struct Inode {
    /// See [`OpenPin`].
    pub open: Mutex<OpenPin>,
    /// See [`Inode::link_gate`].
    link_gate: RwLock<()>,
    /// A metadata-only descriptor, or nothing if it has been parked.
    ///
    /// Shared rather than owned so that parking is never a race: a reclaimer
    /// takes the `Arc` out of the slot, and the descriptor is closed by
    /// whichever thread lets go of it last. A worker mid-syscall keeps it
    /// alive without holding a lock for the duration.
    fd: RwLock<Option<Arc<OwnedFd>>>,
    /// Where the descriptor was, so it can be found again after parking.
    ///
    /// Only meaningful when the slot is empty, and only a hint even then:
    /// whether it still names this file is settled by `(dev, ino)` after the
    /// reopen, never assumed.
    parked_at: Mutex<Option<Parked>>,
    /// The birth time of the file this inode is, on a volume whose numbers do
    /// not identify a file alone ([`Registry::identified`]); `None` elsewhere.
    born: Mutex<Option<(i64, i64)>>,
    /// The name the guest last reached this inode by; see [`Place`].
    place: Mutex<Option<Place>>,
    /// The reference bit of a clock: set on use, cleared as the reclaimer
    /// passes. An inode found with it clear is one nothing has touched since
    /// the last sweep.
    used: AtomicBool,
    /// Whether the slot currently holds a descriptor.
    ///
    /// A mirror of `fd.is_some()`, kept so the reclaimer can skip an inode
    /// without taking its lock — and, more to the point, so it skips parked
    /// ones at all. A parked inode is by definition not being used, so its
    /// reference bit stays clear forever and it is the *first* thing every
    /// sweep chooses. Without this it fills the batch, `park()` refuses it for
    /// having nothing to park, and the sweep frees nothing while reporting
    /// that it looked at sixteen thousand candidates.
    held: AtomicBool,
    /// The registry's running totals.
    ///
    /// Held here rather than adjusted by the registry because every edge that
    /// moves them is an inode's own: construction, parking, reviving a parked
    /// one, and being dropped. Splitting the accounting across the two is how
    /// the first version came to leak — parking decremented, reviving did not
    /// increment, and the tally drifted down until it stopped triggering a
    /// reclaim while the real descriptor count climbed to the kernel's ceiling.
    census: Arc<Census>,
    /// The network volume this inode is on, if it is on one, as known when
    /// it was made: what it may hold there ([`crate::remote`]). Fixed for
    /// the inode's life, so every edge that counts it in counts it out.
    remote: Option<Arc<crate::remote::Remote>>,
    /// Host identity, which is what makes two paths to one file share a
    /// `nodeid` — as hard links must. Atomics because an inode born pending
    /// (acknowledged before its create has been applied) binds its real
    /// identity when the apply lands; for every other inode they are set at
    /// construction and never move.
    dev: std::sync::atomic::AtomicI64,
    ino: AtomicU64,
    pub is_dir: bool,
    pub is_symlink: bool,
    /// How many times the guest has been told about this inode.
    lookups: Mutex<u64>,
    /// Writes acknowledged to the guest but not yet applied to the host file.
    ///
    /// Nonzero is what makes this inode "dirty": a read of its bytes must
    /// wait for the apply queue, and its reported size must take the overlay
    /// below into account.
    dirty: AtomicU32,
    /// The size the guest believes, while writes are still queued: the
    /// furthest end of any acknowledged write. Zero whenever `dirty` is zero,
    /// which is what lets `overlay_size` be an unconditional `max`.
    pending_size: AtomicU64,
    /// The errno of a queued write that failed, parked here for the next
    /// operation on this file to report — the same posture as the kernel's
    /// own writeback. Taken (cleared) when reported.
    write_error: Mutex<Option<i32>>,
    /// Where operations on this inode now belong: the inode a clone put in
    /// its place. The guest's open descriptor still names this one — FICLONE
    /// on Linux leaves the descriptor looking at the cloned bytes — so any
    /// request arriving here is answered by the replacement. Zero is none.
    forward: AtomicU64,
    /// A pending create the guest has since replaced — cloned over, renamed
    /// over, or unlinked — before its job ran. The job then does nothing:
    /// the file was never going to be observed, and skipping it is one APFS
    /// operation fewer on a queue that is the bottleneck.
    cancelled: AtomicBool,
    /// True from an acknowledged CREATE until the apply queue performs it.
    ///
    /// A pending inode has no descriptor and no host identity yet: `dev`/
    /// `ino` hold a provisional number, attribute replies come from
    /// `pending_meta`, and anything that genuinely needs the host file
    /// drains the queue first. `bind` ends the state.
    pending: AtomicBool,
    /// What the guest was told at creation, until the host file can answer.
    pending_meta: Mutex<Option<PendingMeta>>,
    /// Children promised inside this directory but not yet applied, by name.
    ///
    /// The overlay that keeps lookups truthful while creates are queued: a
    /// name in here resolves to its pending inode, never to ENOENT. Kept on
    /// the parent because that is who lookup asks.
    pending_children: Mutex<std::collections::HashMap<Vec<u8>, u64>>,
    /// Mirror of `pending_children.len()`, so the empty case — every
    /// directory, almost always — costs one load and no lock.
    pending_count: AtomicUsize,
    /// Names removed from this directory by acknowledged unlinks that have
    /// not applied yet: the host still lists them, the guest must not.
    /// Counted: one name can be promised away by two operations at once (an
    /// unlink, a create of the name, an unlink again), and the first to
    /// apply must not take the second's promise with it.
    pending_gone: Mutex<std::collections::HashMap<Vec<u8>, usize>>,
    /// Mirror of `pending_gone.len()`, same reason as `pending_count`.
    gone_count: AtomicUsize,
    /// Names promised to this inode by queued renames and links, which
    /// resolve to it until their jobs land. It outlives the guest's memory
    /// of it until then: a reset of the guest's caches has it forget every
    /// nodeid and look each name up again, and a promise whose inode had
    /// gone sent the lookup to a host that had not renamed yet (Postgres:
    /// "could not locate a valid checkpoint record").
    promised: AtomicUsize,
    /// The guest forgot this inode while a name was still promised to it;
    /// the job that keeps the last promise finishes the forget.
    forget_deferred: AtomicBool,
    /// Queued operations that will change this inode's *metadata* — an
    /// unlink of one of its names changes the link count — counted so a
    /// GETATTR knows a host stat would be stale.
    meta_shadow: AtomicU32,
    /// The apply-queue sequence number of the last job that touches this
    /// inode: its own create or writes, or — for a directory — the naming
    /// operations inside it. A barrier waits to here and no further.
    settle_seq: AtomicU64,
    /// Who a container says owns this file ([`crate::ownership`]), read at
    /// most once while the share records owners at all.
    owner: Mutex<crate::ownership::Owner>,
    /// For a directory: whether anything directly inside it may have one.
    mark: Mutex<crate::ownership::Mark>,
    /// Our own nodeid, once the registry has issued it: what a queued job
    /// names to be ordered against the other jobs on this inode.
    id: AtomicU64,
    /// Links acknowledged to this inode and not yet made: what readers add
    /// to the host's link count.
    extra_links: AtomicU32,
    /// Setattrs acknowledged but not yet applied, and what they promised.
    attr_pending: AtomicU32,
    attr_override: Mutex<AttrOverride>,
    /// The batch an unapplied setattr job will read when it runs, and the
    /// job's sequence number: a later setattr can merge into it rather than
    /// queue a job of its own — as long as no write has been acknowledged
    /// since, because a write moves mtime and the batch must land after it.
    attr_batch: Mutex<Option<AttrBatch>>,
    last_write_seq: AtomicU64,
}

/// What a pending inode will be once its job lands.
#[derive(Clone, Copy)]
pub enum PendingKind {
    File,
    Directory,
    Symlink,
}

/// The attributes a pending file was promised at creation, and any it has
/// been promised since by a queued setattr.
#[derive(Clone, Copy)]
pub struct PendingMeta {
    pub mode: u32,
    /// Seconds and nanoseconds since the epoch, captured at acknowledgement.
    pub born: (i64, i64),
    pub atime: (i64, i64),
    pub mtime: (i64, i64),
}

/// A setattr job's batch, open to merges until the job takes it: the job's
/// sequence number once it has one, and the values it will apply.
type AttrBatch = (Option<u64>, Arc<Mutex<AttrOverride>>);

/// A snapshot of an inode's promises; see [`Inode::overlay`].
#[derive(Clone, Copy, Default)]
pub struct Overlay {
    pub size: Option<u64>,
    pub attrs: Option<AttrOverride>,
    /// Links promised and not yet made.
    pub links: u32,
}

impl Overlay {
    pub fn is_empty(&self) -> bool {
        self.size.is_none() && self.attrs.is_none() && self.links == 0
    }
}

/// Attributes a bound inode has been promised by setattrs still on the
/// queue. Reads must show them; the host stat lags until the jobs land.
#[derive(Clone, Copy, Default)]
pub struct AttrOverride {
    pub mode: Option<u32>,
    pub atime: Option<(i64, i64)>,
    pub mtime: Option<(i64, i64)>,
    /// Applied already by the job that bound the inode, so the batch's own
    /// job has only bookkeeping left.
    pub landed: bool,
}

/// The descriptors every share of one process holds, against one budget.
///
/// Each share used to count only its own against three quarters of the
/// process's ceiling, so two shares in use at once could together reach it,
/// and the guest saw EMFILE (the failure of issue #46, by another road). A
/// machine's shares now count into one pool; each still parks only its own.
#[derive(Debug, Clone, Default)]
pub struct Pool {
    descriptors: Arc<AtomicUsize>,
    holders: Arc<Holders>,
    /// The network volumes the shares have learned, each with what it may
    /// hold of its server's handles ([`crate::remote`]).
    remotes: Arc<crate::remote::Remotes>,
    /// Revivals of parked inodes across the pool, and of those, the ones a
    /// sweep tried, promoting a directory into room under the budget. What
    /// is left is what requests revived ([`Pool::revived_on_demand`]).
    reopens: Arc<AtomicU64>,
    promotions: Arc<AtomicU64>,
    /// Of the revivals, directories'. A sweep promotes only directories.
    dir_reopens: Arc<AtomicU64>,
    /// When the shares last let go because the Mac's file table was full; see
    /// [`Pool::relieve_system`].
    relieved: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    /// How far the shares' budgets are lowered while the Mac's file table is
    /// short of room ([`Squeeze`]).
    squeeze: Arc<Squeeze>,
    /// Set while one share has the others sweep ([`Pool::reclaim_others`]).
    reclaiming_others: Arc<AtomicBool>,
}

/// A share's hold on the Mac's files, which it can let go of a device at a
/// time: a volume cannot be ejected while anything has a file on it open.
pub trait Release: Send + Sync {
    /// Closes every descriptor held on `dev`, returning how many it closed.
    fn release_device(&self, dev: i64) -> usize;
    /// Closes every descriptor held idle on `dev`, a network volume whose
    /// server has refused an open, returning how many it closed. What is in
    /// use stays open until its operation finishes, and the volume stays
    /// known.
    fn relieve_device(&self, dev: i64) -> usize;
    /// Lets go of what this share holds, and lowers its budget, because the
    /// Mac's file table is full. What is in use stays open until its
    /// operation finishes. Returns how many descriptors it closed. See
    /// [`Registry::relieve_system`].
    fn relieve_system(&self) -> usize {
        0
    }

    /// Sweeps this share's cold descriptors, as a request to it would, unless
    /// it is `asking`: the pool's count is over its budget and the share
    /// that found it so holds little of it ([`Pool::reclaim_others`]).
    fn reclaim_unless(&self, _asking: &Registry) {}
}

/// What an open was refused for want of, when it was room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortage {
    /// The Mac's file table is full: every share of the machine lets go.
    Table,
    /// The server behind this network volume is out of handles: the shares
    /// let go of what they hold on it ([`crate::remote`]).
    Volume(i64),
}

impl Shortage {
    /// What an open refused with `errno` was short of, on `remote`, the
    /// device if it is a network volume.
    ///
    /// `ENFILE` is the Mac's table on the Mac's own disks. On a network volume
    /// it may be the server's (a client passes on what the server said), so
    /// there it is the table only if the table is nearly full when asked.
    pub fn of(errno: i32, remote: Option<i64>) -> Option<Shortage> {
        let table_full =
            || crate::sys::file_table().is_some_and(|(open, most)| open * 16 >= most * 15);
        if crate::remote::is_full_table(errno) && (remote.is_none() || table_full()) {
            return Some(Shortage::Table);
        }
        match remote {
            Some(dev) if crate::remote::is_refusal(errno) => Some(Shortage::Volume(dev)),
            _ => None,
        }
    }
}

/// How far a pool's budgets are lowered because the Mac's file table ran
/// out of room: each refusal halves them, to no less than [`LOWEST_BUDGET`],
/// and each [`RECOVER_EVERY`] in which the table has had room since doubles
/// them back, to where they were.
///
/// The table is the whole Mac's, and whatever filled it is usually another
/// program, so a lowered budget is a loan, not a lesson. A network volume's
/// allowance is learned, because the server's limit cannot be known; the
/// table's size can be (`kern.maxfiles`), and how full it is.
#[derive(Debug, Default)]
struct Squeeze {
    halvings: AtomicU32,
    /// When the budgets last moved, either way.
    moved: Mutex<Option<std::time::Instant>>,
}

/// How long a lowered budget is held before it is raised again, a step at a
/// time, if the Mac's table has room by then.
const RECOVER_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// The most a pool's budgets are halved, by refusal after refusal.
const MOST_HALVINGS: u32 = 8;

impl Squeeze {
    /// `budget` as it is while the table is short of room.
    fn apply(&self, budget: usize) -> usize {
        if self.halvings.load(Ordering::Relaxed) == 0 {
            return budget;
        }
        self.recover();
        let halvings = self.halvings.load(Ordering::Relaxed);
        if halvings == 0 {
            return budget;
        }
        // Never below the floor, and never raised: a budget a test or an
        // operator set below the floor keeps it.
        (budget >> halvings).max(LOWEST_BUDGET).min(budget)
    }

    /// Lowers the budgets a step, for a refusal.
    fn tighten(&self) -> u32 {
        let mut moved = self.moved.lock().expect("squeeze poisoned");
        let halvings = (self.halvings.load(Ordering::Relaxed) + 1).min(MOST_HALVINGS);
        self.halvings.store(halvings, Ordering::Relaxed);
        *moved = Some(std::time::Instant::now());
        halvings
    }

    /// Raises the budgets a step once [`RECOVER_EVERY`] has passed with the
    /// Mac's table no more than three quarters full. Checked as budgets are
    /// read, and only while they are lowered.
    fn recover(&self) {
        let Ok(mut moved) = self.moved.try_lock() else {
            return;
        };
        if moved.is_some_and(|at| at.elapsed() < RECOVER_EVERY) {
            return;
        }
        *moved = Some(std::time::Instant::now());
        if !crate::sys::file_table().is_some_and(|(open, most)| open * 4 <= most * 3) {
            return;
        }
        let halvings = self.halvings.load(Ordering::Relaxed).saturating_sub(1);
        self.halvings.store(halvings, Ordering::Relaxed);
        tracing::info!(
            halvings,
            "the Mac's file table has room again; lighter's shares hold more"
        );
    }
}

#[derive(Default)]
struct Holders(std::sync::Mutex<Vec<std::sync::Weak<dyn Release>>>);

impl std::fmt::Debug for Holders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Holders")
    }
}

impl Pool {
    /// Adds a share to those [`Pool::release_device`] asks.
    pub fn enroll(&self, holder: std::sync::Weak<dyn Release>) {
        let mut holders = self.holders.0.lock().expect("pool holders poisoned");
        holders.retain(|h| h.strong_count() > 0);
        holders.push(holder);
    }

    /// Has every share in the pool close what it holds on `dev`, returning
    /// how many descriptors that closed.
    pub fn release_device(&self, dev: i64) -> usize {
        let holders: Vec<_> = self
            .holders
            .0
            .lock()
            .expect("pool holders poisoned")
            .iter()
            .filter_map(|h| h.upgrade())
            .collect();
        holders.iter().map(|h| h.release_device(dev)).sum()
    }

    /// Has every share in the pool let go of what it holds idle on `dev`,
    /// a network volume whose server refused an open with `errno`, and
    /// lowers the volume's allowance to half of what it held. Returns how
    /// many descriptors that closed.
    pub fn relieve_device(&self, dev: i64, errno: i32) -> usize {
        let Some(remote) = self.remotes.get(dev) else {
            return 0;
        };
        remote.relieve(errno, || {
            let holders: Vec<_> = self
                .holders
                .0
                .lock()
                .expect("pool holders poisoned")
                .iter()
                .filter_map(|h| h.upgrade())
                .collect();
            holders.iter().map(|h| h.relieve_device(dev)).sum()
        })
    }

    /// The network volume `dev` is, if it is one.
    pub fn remote(&self, dev: i64) -> Option<Arc<crate::remote::Remote>> {
        self.remotes.get(dev)
    }

    /// How many parked inodes the pool's shares have revived because a
    /// request needed one, leaving out the directories a sweep promoted.
    ///
    /// The sweep's promotions follow the clock (a share over budget is swept
    /// every [`SWEEP_EVERY_MS`]), so a slower run promotes more; what a
    /// request revives does not depend on how long the run took. [`REOPENS`]
    /// counts both, and every share's in the process.
    pub fn revived_on_demand(&self) -> u64 {
        self.reopens.load(Ordering::Relaxed) - self.promotions.load(Ordering::Relaxed)
    }

    /// Of [`Pool::revived_on_demand`], the directories.
    pub fn dirs_revived_on_demand(&self) -> u64 {
        self.dir_reopens.load(Ordering::Relaxed) - self.promotions.load(Ordering::Relaxed)
    }

    /// Has every share of the machine let go of what it holds, because the
    /// Mac's file table is full (`ENFILE`, `errno`), and hold less until the
    /// table has room again: every share parks what it holds idle, and the
    /// budgets halve ([`Squeeze`]). Returns how many descriptors that closed.
    ///
    /// The table is the Mac's, not a volume's, so this is not per volume the
    /// way [`Pool::relieve_device`] is. It is also not repeated: a shortage is
    /// one event, and every worker that meets it at once must not each halve
    /// the budget again. So it runs at most once a second per machine, and the
    /// workers that arrive while it runs wait for it, then retry against a
    /// table with room in it.
    pub fn relieve_system(&self, errno: i32) -> usize {
        let mut relieved = self.relieved.lock().expect("pool relief poisoned");
        if relieved.is_some_and(|at| at.elapsed() < crate::remote::RELIEF_EVERY) {
            return 0;
        }
        let holders: Vec<_> = self
            .holders
            .0
            .lock()
            .expect("pool holders poisoned")
            .iter()
            .filter_map(|h| h.upgrade())
            .collect();
        let halvings = self.squeeze.tighten();
        let closed: usize = holders.iter().map(|h| h.relieve_system()).sum();
        *relieved = Some(std::time::Instant::now());
        tracing::warn!(
            errno,
            closed,
            halvings,
            "the Mac's file table is full; lighter let go of what it held, and holds less until the table has room again"
        );
        closed
    }

    /// Lets go of what `shortage` asks, for an open refused with `errno`.
    /// Returns how many descriptors that closed.
    pub fn relieve(&self, shortage: Shortage, errno: i32) -> usize {
        match shortage {
            Shortage::Table => self.relieve_system(errno),
            Shortage::Volume(dev) => self.relieve_device(dev, errno),
        }
    }

    /// Has every share but `asking` sweep its cold descriptors.
    ///
    /// The budget is the pool's, and each share sweeps only its own, so a
    /// share that had filled the budget and then gone quiet kept it: nothing
    /// asked it to sweep, and a busy share beside it found the pool over
    /// budget, parked every descriptor it opened the moment it was bound,
    /// and had nothing of its own to sweep. One share asks at a time, and a
    /// share asked does not ask again in turn.
    fn reclaim_others(&self, asking: &Registry) {
        if self
            .reclaiming_others
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        let holders: Vec<_> = self
            .holders
            .0
            .lock()
            .expect("pool holders poisoned")
            .iter()
            .filter_map(|h| h.upgrade())
            .collect();
        for holder in holders {
            holder.reclaim_unless(asking);
        }
        self.reclaiming_others.store(false, Ordering::Release);
    }

    /// Descriptors held across the pool.
    pub fn descriptors(&self) -> usize {
        self.descriptors.load(Ordering::Relaxed)
    }
}

/// What a share is holding, counted where it changes.
#[derive(Debug, Default)]
pub struct Census {
    /// Open metadata descriptors, across the share's [`Pool`]. The number
    /// the budget is about.
    descriptors: Arc<AtomicUsize>,
    /// Live `Inode` values, as against how many the table lists. The two
    /// disagreeing means something is holding `Arc`s the table has already
    /// forgotten, which from the outside looks exactly like a descriptor leak
    /// — so it is worth being able to tell them apart.
    inodes: AtomicUsize,
    /// The registry's descriptor budget, mirrored here so an inode reviving
    /// itself can ask whether there is room without a pointer back to the
    /// registry. Zero until the registry sets it. Read through
    /// [`Census::budget`], which lowers it while the Mac's table is short.
    budget: AtomicUsize,
    /// The pool's [`Squeeze`].
    squeeze: Arc<Squeeze>,
    /// Of the pool's descriptors, the ones this share holds.
    held: AtomicUsize,
    /// The pool's network volumes, so an inode can find its own as it is
    /// made.
    remotes: Arc<crate::remote::Remotes>,
    /// The pool's revivals ([`Pool::revived_on_demand`]).
    reopens: Arc<AtomicU64>,
    promotions: Arc<AtomicU64>,
    dir_reopens: Arc<AtomicU64>,
}

impl Census {
    fn descriptors(&self) -> usize {
        self.descriptors.load(Ordering::Relaxed)
    }

    fn budget(&self) -> usize {
        self.squeeze.apply(self.budget.load(Ordering::Relaxed))
    }

    fn inodes(&self) -> usize {
        self.inodes.load(Ordering::Relaxed)
    }
}

impl Drop for Inode {
    fn drop(&mut self) {
        self.census.inodes.fetch_sub(1, Ordering::Relaxed);
        if self.fd.get_mut().expect("inode slot poisoned").is_some() {
            self.uncount_resident();
        }
    }
}

/// A descriptor borrowed from an inode for the length of one operation.
///
/// Holding it keeps the descriptor open even if the reclaimer parks the inode
/// underneath — which is the whole point, because otherwise every call site
/// would need to hold a lock across its syscall.
pub struct Reference(Arc<OwnedFd>);

impl Reference {
    pub fn raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

impl Inode {
    fn new(
        fd: OwnedFd,
        dev: i64,
        ino: u64,
        is_dir: bool,
        is_symlink: bool,
        lookups: u64,
        census: Arc<Census>,
    ) -> Inode {
        census.inodes.fetch_add(1, Ordering::Relaxed);
        let remote = census.remotes.get(dev);
        let inode = Inode {
            open: Mutex::new(OpenPin::default()),
            link_gate: RwLock::new(()),
            fd: RwLock::new(Some(Arc::new(fd))),
            parked_at: Mutex::new(None),
            born: Mutex::new(None),
            place: Mutex::new(None),
            used: AtomicBool::new(true),
            held: AtomicBool::new(true),
            census,
            remote,
            dev: std::sync::atomic::AtomicI64::new(dev),
            ino: AtomicU64::new(ino),
            is_dir,
            is_symlink,
            lookups: Mutex::new(lookups),
            dirty: AtomicU32::new(0),
            pending_size: AtomicU64::new(0),
            write_error: Mutex::new(None),
            forward: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            pending: AtomicBool::new(false),
            pending_meta: Mutex::new(None),
            pending_children: Mutex::new(std::collections::HashMap::new()),
            pending_count: AtomicUsize::new(0),
            pending_gone: Mutex::new(std::collections::HashMap::new()),
            gone_count: AtomicUsize::new(0),
            promised: AtomicUsize::new(0),
            forget_deferred: AtomicBool::new(false),
            meta_shadow: AtomicU32::new(0),
            settle_seq: AtomicU64::new(0),
            owner: Mutex::new(crate::ownership::Owner::Unknown),
            mark: Mutex::new(crate::ownership::Mark::Unknown),
            id: AtomicU64::new(0),
            extra_links: AtomicU32::new(0),
            attr_pending: AtomicU32::new(0),
            attr_override: Mutex::new(AttrOverride::default()),
            attr_batch: Mutex::new(None),
            last_write_seq: AtomicU64::new(0),
        };
        inode.count_resident();
        inode
    }

    /// Counts a descriptor the slot has just come to hold: in the pool,
    /// and on the inode's network volume if it is on one. Every edge that
    /// fills the slot calls it, and [`Inode::uncount_resident`] every edge
    /// that empties it; split across callers, the tallies drift.
    fn count_resident(&self) {
        self.census.descriptors.fetch_add(1, Ordering::Relaxed);
        self.census.held.fetch_add(1, Ordering::Relaxed);
        if let Some(remote) = &self.remote {
            remote.held();
        }
    }

    fn uncount_resident(&self) {
        self.census.descriptors.fetch_sub(1, Ordering::Relaxed);
        self.census.held.fetch_sub(1, Ordering::Relaxed);
        if let Some(remote) = &self.remote {
            remote.released();
        }
    }

    /// Whether this inode may keep a descriptor of its own between
    /// operations: a directory, which every name inside it is reached
    /// through, and on a network volume only while the volume has room
    /// ([`crate::remote`]). A file never does. It is reached through its
    /// directory and its name, or its identity, when it is needed; held, one
    /// per file the guest remembered came to a hundred thousand descriptors
    /// on a large tree and bought nothing, because a metadata-only descriptor
    /// does not keep an open file's contents either. What does is the guest
    /// saying which files it has open ([`crate::server`], guest patch 0057).
    fn may_hold(&self) -> bool {
        self.is_dir && self.remote.as_ref().is_none_or(|remote| remote.room())
    }

    /// The network volume this inode is on, if it is on one.
    pub fn remote(&self) -> Option<&Arc<crate::remote::Remote>> {
        self.remote.as_ref()
    }

    /// An inode acknowledged before it exists: no descriptor, provisional
    /// identity, attributes served from `meta` until [`Registry::bind_pending`].
    fn new_pending(
        dev: i64,
        ino: u64,
        meta: PendingMeta,
        kind: PendingKind,
        census: Arc<Census>,
    ) -> Inode {
        census.inodes.fetch_add(1, Ordering::Relaxed);
        let remote = census.remotes.get(dev);
        Inode {
            open: Mutex::new(OpenPin::default()),
            link_gate: RwLock::new(()),
            fd: RwLock::new(None),
            parked_at: Mutex::new(None),
            born: Mutex::new(None),
            place: Mutex::new(None),
            used: AtomicBool::new(true),
            held: AtomicBool::new(false),
            census,
            remote,
            dev: std::sync::atomic::AtomicI64::new(dev),
            ino: AtomicU64::new(ino),
            is_dir: matches!(kind, PendingKind::Directory),
            is_symlink: matches!(kind, PendingKind::Symlink),
            lookups: Mutex::new(1),
            dirty: AtomicU32::new(0),
            pending_size: AtomicU64::new(0),
            write_error: Mutex::new(None),
            forward: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            pending: AtomicBool::new(true),
            pending_meta: Mutex::new(Some(meta)),
            pending_children: Mutex::new(std::collections::HashMap::new()),
            pending_count: AtomicUsize::new(0),
            pending_gone: Mutex::new(std::collections::HashMap::new()),
            gone_count: AtomicUsize::new(0),
            promised: AtomicUsize::new(0),
            forget_deferred: AtomicBool::new(false),
            meta_shadow: AtomicU32::new(0),
            settle_seq: AtomicU64::new(0),
            owner: Mutex::new(crate::ownership::Owner::Unknown),
            mark: Mutex::new(crate::ownership::Mark::Unknown),
            id: AtomicU64::new(0),
            extra_links: AtomicU32::new(0),
            attr_pending: AtomicU32::new(0),
            attr_override: Mutex::new(AttrOverride::default()),
            attr_batch: Mutex::new(None),
            last_write_seq: AtomicU64::new(0),
        }
    }

    /// The inode number the guest is told: the host's, or until there is one
    /// a temporary number.
    pub fn guest_ino(&self) -> u64 {
        let ino = self.ino();
        if ino & PROVISIONAL_INO == 0 {
            ino
        } else {
            TEMPORARY_INO | (ino & !PROVISIONAL_INO)
        }
    }

    pub fn is_pending(&self) -> bool {
        self.pending.load(Ordering::Relaxed)
    }

    /// Withdraws a pending create whose file the guest has already replaced.
    /// Only meaningful while still pending; returns whether it was.
    pub fn cancel_pending(&self) -> bool {
        if !self.pending.load(Ordering::Relaxed) {
            return false;
        }
        self.cancelled.store(true, Ordering::Relaxed);
        true
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    /// Redirects everything that arrives at this inode to `nodeid`.
    pub fn forward_to(&self, nodeid: u64) {
        self.forward.store(nodeid, Ordering::Relaxed);
    }

    pub fn forwarded(&self) -> Option<u64> {
        match self.forward.load(Ordering::Relaxed) {
            0 => None,
            id => Some(id),
        }
    }

    /// A held write moved the promised modification time to now.
    pub fn note_write_time(&self) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        if let Some(meta) = self
            .pending_meta
            .lock()
            .expect("pending meta poisoned")
            .as_mut()
        {
            meta.mtime = (now.as_secs() as i64, now.subsec_nanos() as i64);
        }
    }

    pub fn pending_meta(&self) -> Option<PendingMeta> {
        *self.pending_meta.lock().expect("pending meta poisoned")
    }

    /// The apply queue performed the create: install the descriptor and the
    /// real identity, and let the host file answer from here on.
    fn bind(&self, fd: OwnedFd, dev: i64, ino: u64) {
        self.dev.store(dev, Ordering::Relaxed);
        self.ino.store(ino, Ordering::Relaxed);
        *self.fd.write().expect("inode slot poisoned") = Some(Arc::new(fd));
        self.count_resident();
        self.held.store(true, Ordering::Relaxed);
        *self.pending_meta.lock().expect("pending meta poisoned") = None;
        self.pending.store(false, Ordering::Relaxed);
    }

    /// Binds a real identity with no descriptor: the inode is born parked,
    /// at its identity path, and opens itself on first use.
    ///
    /// For a file the guest will most likely never touch again — pnpm's
    /// sixty thousand imports an install — the descriptor the bound path
    /// opens is one the sweep closes moments later, at a full share
    /// immediately: an open, a stat, a path query and a close, all for
    /// nothing. Parked from birth, the file costs the clone and one stat.
    fn bind_parked(&self, dev: i64, ino: u64, birthtime: (i64, i64)) {
        self.dev.store(dev, Ordering::Relaxed);
        self.ino.store(ino, Ordering::Relaxed);
        *self.parked_at.lock().expect("parked path poisoned") = Some(Parked {
            path: PathBuf::from(format!("/.vol/{dev}/{ino}")),
            birthtime,
        });
        *self.pending_meta.lock().expect("pending meta poisoned") = None;
        self.pending.store(false, Ordering::Relaxed);
    }

    /// The create itself failed; the file will never exist. The errno parks
    /// where the next operation on this inode reports it.
    pub fn bind_failed(&self, errno: i32) {
        self.write_error
            .lock()
            .expect("write error poisoned")
            .get_or_insert(errno);
        // Pending ends here even in failure — a barrier loops while the flag
        // is up, and a corpse that stays "pending" forever would hold it up
        // forever. With no descriptor and no parked path, `reference` answers
        // ESTALE, which is the truth about this file.
        self.pending.store(false, Ordering::Relaxed);
    }

    /// Promises `name` inside this directory to the pending inode `nodeid`.
    pub fn add_pending_child(&self, name: &[u8], nodeid: u64) {
        let mut children = self
            .pending_children
            .lock()
            .expect("pending children poisoned");
        children.insert(name.to_vec(), nodeid);
        self.pending_count.store(children.len(), Ordering::Relaxed);
    }

    /// The promise is settled (kept or failed); the host directory answers
    /// now — unless a later promise has taken the name, in which case that
    /// one is the truth and this removal must not erase it.
    pub fn remove_pending_child(&self, name: &[u8], nodeid: u64) {
        let mut children = self
            .pending_children
            .lock()
            .expect("pending children poisoned");
        if children.get(name) == Some(&nodeid) {
            children.remove(name);
        }
        self.pending_count.store(children.len(), Ordering::Relaxed);
    }

    /// The pending inode `name` resolves to, if it is promised here.
    /// Whether names under this directory are still promises — children
    /// whose creation is queued, or names whose removal is. A directory
    /// holding promises outlives the guest's memory of it: a host change
    /// that withdraws its entry has the guest forget the nodeid and look the
    /// name up again, and it must find the same inode, or the promises are
    /// lost to whatever the second inode resolves.
    /// A name is promised to this inode by a queued rename or link.
    pub fn promise(&self) {
        self.promised.fetch_add(1, Ordering::AcqRel);
    }

    /// The job behind a [`Inode::promise`] has landed. True when it kept
    /// the last promise and the guest had forgotten the inode meanwhile: the
    /// caller finishes the forget (`Registry::release_if_unwanted`). Only
    /// then: an inode the guest has not forgotten may have no lookups of its
    /// own and still be in use, as a held create's is.
    pub fn unpromise(&self) -> bool {
        self.promised.fetch_sub(1, Ordering::AcqRel) == 1
            && self.forget_deferred.swap(false, Ordering::AcqRel)
    }

    /// Whether a queued rename or link still names this inode.
    pub fn is_promised(&self) -> bool {
        self.promised.load(Ordering::Acquire) != 0
    }

    pub fn has_promises(&self) -> bool {
        self.pending_count.load(Ordering::Relaxed) != 0
            || !self
                .pending_gone
                .lock()
                .expect("pending gone poisoned")
                .is_empty()
    }

    pub fn pending_child(&self, name: &[u8]) -> Option<u64> {
        if self.pending_count.load(Ordering::Relaxed) == 0 {
            return None;
        }
        self.pending_children
            .lock()
            .expect("pending children poisoned")
            .get(name)
            .copied()
    }

    pub fn has_pending_children(&self) -> bool {
        self.pending_count.load(Ordering::Relaxed) != 0
    }

    /// Promises that `name` is gone from this directory.
    pub fn add_pending_gone(&self, name: &[u8]) {
        let mut gone = self.pending_gone.lock().expect("pending gone poisoned");
        *gone.entry(name.to_vec()).or_insert(0) += 1;
        self.gone_count.store(gone.len(), Ordering::Relaxed);
    }

    /// The unlink applied (or failed, loudly); the host answers again.
    pub fn remove_pending_gone(&self, name: &[u8]) {
        let mut gone = self.pending_gone.lock().expect("pending gone poisoned");
        if let Some(promises) = gone.get_mut(name) {
            *promises -= 1;
            if *promises == 0 {
                gone.remove(name);
            }
        }
        self.gone_count.store(gone.len(), Ordering::Relaxed);
    }

    /// Whether `name` has been promised away.
    pub fn name_pending_gone(&self, name: &[u8]) -> bool {
        if self.gone_count.load(Ordering::Relaxed) == 0 {
            return false;
        }
        self.pending_gone
            .lock()
            .expect("pending gone poisoned")
            .contains_key(name)
    }

    /// A write job with this sequence number was queued: any setattr batch
    /// opened before it must not absorb later setattrs.
    pub fn note_write(&self, seq: u64) {
        self.last_write_seq.fetch_max(seq, Ordering::Relaxed);
    }

    /// Merges a setattr into the batch of a job still waiting to run, if
    /// there is one and no write has been queued since it was opened.
    /// Returns whether it merged; if not the caller queues a job and opens a
    /// batch with [`Inode::open_attr_batch`].
    pub fn merge_attr(&self, change: AttrOverride) -> bool {
        let batch = self.attr_batch.lock().expect("attr batch poisoned");
        let Some((seq, values)) = batch.as_ref() else {
            return false;
        };
        // A batch queued before a write must not absorb a change meant to
        // land after it — the write would clobber the time. A batch not yet
        // stamped is newer than any write acknowledged so far.
        if seq.is_some_and(|seq| seq <= self.last_write_seq.load(Ordering::Relaxed)) {
            return false;
        }
        let mut values = values.lock().expect("attr batch poisoned");
        if change.mode.is_some() {
            values.mode = change.mode;
        }
        if change.atime.is_some() {
            values.atime = change.atime;
        }
        if change.mtime.is_some() {
            values.mtime = change.mtime;
        }
        true
    }

    /// Opens the batch a setattr job about to be queued will read.
    ///
    /// Opened BEFORE the job is pushed, and identified by the batch itself
    /// rather than by the job's sequence number, because the number does
    /// not exist until the push returns — and on an empty queue the job can
    /// run before it does. Opened after, the job had already come and gone,
    /// the batch stayed open with nothing behind it, and the next chmod
    /// merged into it and was never applied: mode 600 after a chmod to 755,
    /// once in six boots.
    pub fn open_attr_batch(&self, values: Arc<Mutex<AttrOverride>>) {
        *self.attr_batch.lock().expect("attr batch poisoned") = Some((None, values));
    }

    /// The open batch, if any, for a job that can land it in passing —
    /// the clone that binds this inode chmods and utimes the file it just
    /// made, which spares the serial lane a job per imported file.
    pub fn open_attr_batch_values(&self) -> Option<Arc<Mutex<AttrOverride>>> {
        self.attr_batch
            .lock()
            .expect("attr batch poisoned")
            .as_ref()
            .map(|(_, values)| values.clone())
    }

    /// The job for `values` has its sequence number now.
    pub fn stamp_attr_batch(&self, seq: u64, values: &Arc<Mutex<AttrOverride>>) {
        let mut batch = self.attr_batch.lock().expect("attr batch poisoned");
        if let Some((open_seq, open)) = batch.as_mut()
            && Arc::ptr_eq(open, values)
        {
            *open_seq = Some(seq);
        }
    }

    /// The job for `values` is about to run: its batch is closed to merges
    /// from here on, and its contents are what to apply. `None` when a newer
    /// batch has replaced it, in which case the job applies its own copy.
    pub fn take_attr_batch(&self, values: &Arc<Mutex<AttrOverride>>) -> Option<AttrOverride> {
        let mut batch = self.attr_batch.lock().expect("attr batch poisoned");
        match batch.as_ref() {
            Some((_, open)) if Arc::ptr_eq(open, values) => {
                let taken = *values.lock().expect("attr batch poisoned");
                *batch = None;
                Some(taken)
            }
            _ => None,
        }
    }

    /// A setattr has been acknowledged: what it promised is the truth until
    /// the job lands. A pending inode takes it into its meta; a bound one
    /// into an override the readers apply over the host stat.
    pub fn attr_acked(&self, change: AttrOverride) {
        self.attr_pending.fetch_add(1, Ordering::Relaxed);
        let mut meta = self.pending_meta.lock().expect("pending meta poisoned");
        if let Some(meta) = meta.as_mut() {
            if let Some(mode) = change.mode {
                meta.mode = (meta.mode & !0o7777) | (mode & 0o7777);
            }
            if let Some(atime) = change.atime {
                meta.atime = atime;
            }
            if let Some(mtime) = change.mtime {
                meta.mtime = mtime;
            }
        }
        let mut current = self.attr_override.lock().expect("attr override poisoned");
        if change.mode.is_some() {
            current.mode = change.mode;
        }
        if change.atime.is_some() {
            current.atime = change.atime;
        }
        if change.mtime.is_some() {
            current.mtime = change.mtime;
        }
    }

    /// The setattr was folded into a job already queued: one job, one
    /// decrement, so the count it added is taken back here.
    pub fn attr_merged(&self) {
        self.attr_pending.fetch_sub(1, Ordering::Relaxed);
    }

    /// A queued setattr landed; on the last one the host answers for itself.
    pub fn attr_applied(&self, result: Result<(), i32>) {
        if let Err(errno) = result {
            self.write_error
                .lock()
                .expect("write error poisoned")
                .get_or_insert(errno);
        }
        if self.attr_pending.fetch_sub(1, Ordering::Relaxed) == 1 {
            *self.attr_override.lock().expect("attr override poisoned") = AttrOverride::default();
        }
    }

    /// What a reader must lay over the host stat, if anything.
    /// What the guest has been promised about this file that the host may
    /// not show yet — the size its queued writes reach, the mode and times
    /// its queued setattrs set. Taken BEFORE the host is consulted, never
    /// after: `Server::attr_of` says why.
    pub fn overlay(&self) -> Overlay {
        // The dirty count first, the size second: a write applying between
        // the two clears both, and a `Some(0)` laid over the host's size is
        // the host's size — which is then the truth.
        let size = if self.is_dirty() {
            Some(self.pending_size.load(Ordering::Relaxed))
        } else {
            None
        };
        Overlay {
            size,
            attrs: self.attr_override(),
            links: self.extra_links(),
        }
    }

    pub fn attr_override(&self) -> Option<AttrOverride> {
        if self.attr_pending.load(Ordering::Relaxed) == 0 {
            return None;
        }
        Some(*self.attr_override.lock().expect("attr override poisoned"))
    }

    pub fn has_pending_attrs(&self) -> bool {
        self.attr_pending.load(Ordering::Relaxed) != 0
    }

    /// Remembers that the job with this sequence number touches this inode.
    pub fn settled_by(&self, seq: u64) {
        self.settle_seq.fetch_max(seq, Ordering::Relaxed);
    }

    /// The sequence a barrier on this inode must wait to.
    /// A link to this inode has been acknowledged and is queued.
    pub fn link_acked(&self) {
        self.extra_links.fetch_add(1, Ordering::Relaxed);
    }

    /// A queued link landed, or failed; either way the host answers now.
    pub fn link_applied(&self) {
        self.extra_links.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn extra_links(&self) -> u32 {
        self.extra_links.load(Ordering::Relaxed)
    }

    /// Held by a reader of this file's link count across its two reads (the
    /// promise, then the host), and exclusively by a queued link across
    /// landing on the host and withdrawing its promise, so no reader sees
    /// both the landed link and its promise.
    pub fn link_gate(&self) -> std::sync::RwLockReadGuard<'_, ()> {
        self.link_gate.read().expect("link gate poisoned")
    }

    pub fn link_gate_exclusive(&self) -> std::sync::RwLockWriteGuard<'_, ()> {
        self.link_gate.write().expect("link gate poisoned")
    }

    /// The nodeid the registry issued for this inode; see [`Registry`].
    pub fn id(&self) -> u64 {
        self.id.load(Ordering::Relaxed)
    }

    pub fn settle_seq(&self) -> u64 {
        self.settle_seq.load(Ordering::Relaxed)
    }

    pub fn owner(&self) -> crate::ownership::Owner {
        *self.owner.lock().expect("owner poisoned")
    }

    pub fn set_owner(&self, owner: crate::ownership::Owner) {
        *self.owner.lock().expect("owner poisoned") = owner;
    }

    pub fn mark(&self) -> crate::ownership::Mark {
        *self.mark.lock().expect("mark poisoned")
    }

    pub fn set_mark(&self, mark: crate::ownership::Mark) {
        *self.mark.lock().expect("mark poisoned") = mark;
    }

    /// A queued operation will change this inode's metadata when it applies.
    pub fn shadow_meta(&self) {
        self.meta_shadow.fetch_add(1, Ordering::Relaxed);
    }

    pub fn unshadow_meta(&self) {
        self.meta_shadow.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn meta_shadowed(&self) -> bool {
        self.meta_shadow.load(Ordering::Relaxed) != 0
    }

    /// The names promised into this directory, with their inodes.
    pub fn pending_children_snapshot(&self) -> Vec<(Vec<u8>, u64)> {
        if self.pending_count.load(Ordering::Relaxed) == 0 {
            return Vec::new();
        }
        self.pending_children
            .lock()
            .expect("pending children poisoned")
            .iter()
            .map(|(name, id)| (name.clone(), *id))
            .collect()
    }

    /// The names promised away from this directory.
    pub fn pending_gone_snapshot(&self) -> std::collections::HashSet<Vec<u8>> {
        if self.gone_count.load(Ordering::Relaxed) == 0 {
            return std::collections::HashSet::new();
        }
        self.pending_gone
            .lock()
            .expect("pending gone poisoned")
            .keys()
            .cloned()
            .collect()
    }

    /// Whether any queued operation still shadows this directory's listing.
    pub fn listing_shadowed(&self) -> bool {
        self.pending_count.load(Ordering::Relaxed) != 0
            || self.gone_count.load(Ordering::Relaxed) != 0
    }

    /// A write to this file has been acknowledged and queued; `end` is where
    /// it will finish. Called before the job is pushed, which is what makes
    /// the "reset on last applied" in `write_applied` race-free.
    pub fn write_acked(&self, end: u64) {
        self.dirty.fetch_add(1, Ordering::Relaxed);
        self.pending_size.fetch_max(end, Ordering::Relaxed);
    }

    /// A queued write finished. On the last one the overlay resets: the host
    /// file now answers for itself.
    pub fn write_applied(&self, result: Result<(), i32>) {
        if let Err(errno) = result {
            let mut slot = self.write_error.lock().expect("write error poisoned");
            // The first failure is the story; later ones are usually its echo.
            slot.get_or_insert(errno);
        }
        if self.dirty.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.pending_size.store(0, Ordering::Relaxed);
        }
    }

    /// Whether acknowledged writes are still queued.
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed) != 0
    }

    /// The size the guest should be told, given what the host file says.
    pub fn overlay_size(&self, host: u64) -> u64 {
        host.max(self.pending_size.load(Ordering::Relaxed))
    }

    /// Reports and clears a parked write failure, if one is waiting.
    pub fn take_write_error(&self) -> Option<i32> {
        self.write_error
            .lock()
            .expect("write error poisoned")
            .take()
    }

    pub fn dev(&self) -> i64 {
        self.dev.load(Ordering::Relaxed)
    }

    pub fn ino(&self) -> u64 {
        self.ino.load(Ordering::Relaxed)
    }

    /// Borrows the descriptor, reopening it first if it was parked.
    ///
    /// The reopen is where a parked inode discovers it has been overtaken: the
    /// path is reopened and the result checked against `(dev, ino)`, so a name
    /// that now belongs to a different file produces `ESTALE` rather than
    /// silent work on the wrong one.
    /// Records the name the guest just reached this inode by.
    pub fn set_place(&self, parent: &Arc<Inode>, name: &std::ffi::CStr) {
        // A lookup of `..` names the parent under its child, and `.` names
        // an inode under itself. Either would make revival a cycle: the
        // parent reviving through the child that revives through the
        // parent, on one thread, into a lock it already holds — which is a
        // request thread that never answers, and a `cp -a` that timed out.
        let name_bytes = name.to_bytes();
        if name_bytes == b"." || name_bytes == b".." || parent.id() == self.id() {
            return;
        }
        let parent_id = parent.id();
        let mut place = self.place.lock().expect("place poisoned");
        match place.as_ref() {
            Some(current) if current.parent_id == parent_id && current.name.as_c_str() == name => {}
            _ => {
                *place = Some(Place {
                    parent: Arc::downgrade(parent),
                    parent_id,
                    name: name.to_owned(),
                });
            }
        }
    }

    /// The parent and name this inode was last reached by, while the parent
    /// is still registered.
    pub fn place(&self) -> Option<(Arc<Inode>, std::ffi::CString)> {
        let place = self.place.lock().expect("place poisoned");
        let place = place.as_ref()?;
        Some((place.parent.upgrade()?, place.name.clone()))
    }

    /// Where to direct an operation: the resident descriptor when there is
    /// one, otherwise the parent's descriptor and this inode's name, and
    /// only when neither is to hand a revival by identity.
    ///
    /// The middle case is the point. A parked file — every file past the
    /// descriptor budget, which on a stock Mac is most of a package tree —
    /// is operated on through its parent without ever opening it, where
    /// [`Inode::reference`] would open it by absolute path for the one call
    /// and close it again.
    pub fn locate(&self) -> Result<Located, i32> {
        self.used.store(true, Ordering::Relaxed);
        if let Some(fd) = self.fd.read().expect("inode slot poisoned").as_ref() {
            return Ok(Located::Fd(Reference(fd.clone())));
        }
        if let Some((parent, name)) = self.place()
            && let Ok((dir, at)) = parent.at(&name)
        {
            return Ok(Located::At(dir, at));
        }
        Ok(Located::Fd(self.reference()?))
    }

    /// The descriptor to act under and the path from it to `name` here:
    /// this directory's own when it is resident, otherwise the nearest
    /// resident ancestor's and the components between. A parked directory
    /// is never revived to create, stat, rename or unlink a name inside it.
    pub fn at(&self, name: &std::ffi::CStr) -> Result<(Reference, std::ffi::CString), i32> {
        let (dir, prefix) = self.at_dir()?;
        Ok((dir, join(&prefix, name)))
    }

    /// Runs `op` under this directory: with its own descriptor when it is
    /// resident, otherwise the nearest resident ancestor's and the prefix
    /// from there. The path is checked before `op` runs ([`Inode::at_dir`]),
    /// but a rename above can land between the check and the operation —
    /// the queue applies renames on their own lane — so an `ENOENT` through
    /// a prefix is believed only if the prefix still resolves to this
    /// directory afterwards. Most are genuine, a create asking whether its
    /// name is taken, and cost one more fstatat; when the path has gone
    /// from under it, the directory is opened by identity and `op` runs
    /// once more, against what the host has now.
    pub fn under<T>(
        &self,
        op: impl Fn(&Reference, &Option<std::ffi::CString>) -> Result<T, i32>,
    ) -> Result<T, i32> {
        let (dir, prefix) = self.at_dir()?;
        match op(&dir, &prefix) {
            Err(errno) if errno == crate::errno::linux::ENOENT && prefix.is_some() => {
                let still = crate::sys::stat_at(dir.raw_fd(), prefix.as_ref().expect("checked"))
                    .is_ok_and(|st| st.st_ino == self.ino() && st.st_dev as i64 == self.dev());
                if still {
                    return Err(errno);
                }
                let dir = self.reference()?;
                op(&dir, &None)
            }
            other => other,
        }
    }

    /// [`Inode::under`] for one name: `op` gets the descriptor and the path
    /// from it to the name.
    pub fn under_name<T>(
        &self,
        name: &std::ffi::CStr,
        op: impl Fn(std::os::fd::RawFd, &std::ffi::CStr) -> Result<T, i32>,
    ) -> Result<T, i32> {
        self.under(|dir, prefix| op(dir.raw_fd(), &join(prefix, name)))
    }

    /// [`Inode::at`] for several names under one directory: the descriptor
    /// and the prefix to put in front of each, `None` when it is resident.
    ///
    /// The path is the guest's view of where this directory is, and the
    /// host can be behind it: a rename the guest was told is done sits in
    /// the queue until its turn, while a create keyed on this directory
    /// alone runs in a lane of its own. So the path is checked to resolve
    /// to this inode before it is trusted — one `fstatat`, a microsecond —
    /// and when it does not, the directory is opened by identity, which
    /// answers whatever it is called.
    pub fn at_dir(&self) -> Result<(Reference, Option<std::ffi::CString>), i32> {
        self.used.store(true, Ordering::Relaxed);
        if let Some(fd) = self.fd.read().expect("inode slot poisoned").as_ref() {
            return Ok((Reference(fd.clone()), None));
        }
        if let Some((ancestor, path)) = self.nearest_resident()
            && let Ok(st) = crate::sys::stat_at(ancestor.raw_fd(), &path)
            && st.st_ino == self.ino()
            && st.st_dev as i64 == self.dev()
        {
            return Ok((ancestor, Some(path)));
        }
        Ok((self.reference()?, None))
    }

    /// The nearest ancestor holding a descriptor, and the path from it to
    /// here — several components when the directories between are parked.
    ///
    /// A parked directory need never be opened to reach what is inside it:
    /// `openat` resolves the components in the kernel for a microsecond or
    /// two each, where reviving the directory was an open, an fstat and a
    /// close, and then its parent's if that was parked too. On a stock Mac
    /// a package tree's directories alone outrun half the budget, so they
    /// were parked and revived on every create inside them and every lookup
    /// through them — the last of the revivals an install was made of. The
    /// names on the way are real directories' (a symlink is never a parent
    /// here), so nothing is followed that the guest did not walk itself.
    fn nearest_resident(&self) -> Option<(Reference, std::ffi::CString)> {
        let mut path: Vec<u8> = Vec::new();
        let (mut parent, mut name) = self.place()?;
        for _ in 0..256 {
            if path.is_empty() {
                path = name.to_bytes().to_vec();
            } else {
                let mut joined = name.to_bytes().to_vec();
                joined.push(b'/');
                joined.extend_from_slice(&path);
                path = joined;
            }
            if let Some(fd) = parent.fd.read().expect("inode slot poisoned").as_ref() {
                parent.used.store(true, Ordering::Relaxed);
                return Some((Reference(fd.clone()), std::ffi::CString::new(path).ok()?));
            }
            let (next, next_name) = parent.place()?;
            parent = next;
            name = next_name;
        }
        None
    }

    pub fn reference(&self) -> Result<Reference, i32> {
        self.used.store(true, Ordering::Relaxed);
        if let Some(fd) = self.fd.read().expect("inode slot poisoned").as_ref() {
            return Ok(Reference(fd.clone()));
        }
        let mut slot = self.fd.write().expect("inode slot poisoned");
        // Another thread may have revived it between the two locks.
        if let Some(fd) = slot.as_ref() {
            return Ok(Reference(fd.clone()));
        }
        let parked = self
            .parked_at
            .lock()
            .expect("parked path poisoned")
            .clone()
            .ok_or(crate::errno::linux::ESTALE)?;
        let fd = Arc::new(self.reopen(&parked)?);
        // A file's descriptor serves this one operation and is dropped with
        // it (`may_hold`). A directory's is installed. It is what every name
        // inside it is reached through, and reviving it transiently meant
        // reviving its parent transiently too, and that one's parent:
        // profiled at the stock budget, one `openat` per level of the tree on
        // every lookup and every queued job, which was most of what the
        // server did. Installed, it stays until the sweep finds it cold, and
        // the chain above a working directory is resident the next time.
        if !self.may_hold() {
            return Ok(Reference(fd));
        }
        self.held.store(true, Ordering::Relaxed);
        self.count_resident();
        *slot = Some(fd.clone());
        Ok(Reference(fd))
    }

    /// Whether an open of this inode that failed with `errno` is passed on as
    /// it is, rather than read as the file having gone. That is so when the
    /// server behind a network volume has no handle left, or the Mac's file
    /// table is full: the file is there in both cases, and the share lets go
    /// of what it holds and asks again ([`crate::remote`],
    /// [`Pool::relieve_system`]). Asking by another door would be refused by
    /// the same thing.
    pub(crate) fn refuses(&self, errno: i32) -> bool {
        (self.remote.is_some() && crate::remote::is_refusal(errno))
            || crate::remote::is_full_table(errno)
    }

    /// Reopens a parked inode: by its remembered path, and failing that by
    /// its identity.
    ///
    /// The path is tried first and checked against `(dev, ino)`, so a name
    /// that now belongs to a different file cannot be mistaken for ours. When
    /// the path no longer answers — the file was renamed while parked — the
    /// volume can still open the inode itself, via macOS's `/.vol/dev/ino`
    /// namespace. That door needs a stronger check than the numbers: APFS
    /// recycles inode numbers briskly, and `/.vol` would open the recycled
    /// number's new owner with a matching `(dev, ino)` by construction. Birth
    /// time is the tiebreak — it is immutable for the life of a file, so the
    /// same numbers with the same birth time is the same file, and anything
    /// else is `ESTALE`.
    fn reopen(&self, parked: &Parked) -> Result<std::os::fd::OwnedFd, i32> {
        // Every twenty-thousandth revival says where it came from, when the
        // stats are on: the counter alone says how many, not why.
        let nth = REOPENS.fetch_add(1, Ordering::Relaxed);
        self.census.reopens.fetch_add(1, Ordering::Relaxed);
        if self.is_dir {
            self.census.dir_reopens.fetch_add(1, Ordering::Relaxed);
        }
        if std::env::var_os("LIGHTER_FS_REOPEN_TRACE").is_some() {
            eprintln!(
                "REOPEN-TRACE id={} dir={} {}",
                self.id(),
                self.is_dir,
                std::backtrace::Backtrace::force_capture()
            );
        }
        if nth.is_multiple_of(20_000) && std::env::var_os("LIGHTER_FS_STATS").is_some() {
            tracing::warn!(
                id = self.id(),
                dir = self.is_dir,
                "REOPEN-SAMPLE {}",
                std::backtrace::Backtrace::force_capture()
            );
        }
        // Through the parent first: one `openat` on a descriptor the share
        // keeps resident, against a walk of the whole absolute path. A
        // directory revived this way revives its own parent the same way,
        // so a cold subtree costs one open per level and no more.
        //
        // A server refusing the open is said as it is, not as ESTALE: the
        // file is there, its server is out of handles, and the share lets
        // go of its own and asks again ([`crate::remote`]). The other doors
        // lead to the same server.
        if let Some((ancestor, path)) = self.nearest_resident() {
            match crate::sys::open_reference(ancestor.raw_fd(), &path, self.is_symlink) {
                Ok(fd) => {
                    if let Ok(st) = crate::sys::stat_fd(fd.as_raw_fd())
                        && st.st_ino == self.ino()
                        && st.st_dev as i64 == self.dev()
                    {
                        return Ok(fd);
                    }
                }
                Err(errno) if self.refuses(errno) => {
                    return Err(errno);
                }
                Err(_) => {}
            }
        }
        match crate::sys::open_reference_path(&parked.path, self.is_symlink) {
            Ok(fd) => match crate::sys::stat_fd(fd.as_raw_fd()) {
                Ok(st) if st.st_ino == self.ino() && st.st_dev as i64 == self.dev() => {
                    return Ok(fd);
                }
                _ => {}
            },
            Err(errno) if self.refuses(errno) => {
                return Err(errno);
            }
            Err(_) => {}
        }
        let vol = PathBuf::from(format!("/.vol/{}/{}", self.dev(), self.ino()));
        let fd = crate::sys::open_reference_path(&vol, self.is_symlink).map_err(|errno| {
            if crate::remote::is_full_table(errno) {
                errno
            } else {
                crate::errno::linux::ESTALE
            }
        })?;
        match crate::sys::stat_fd(fd.as_raw_fd()) {
            Ok(st)
                if st.st_ino == self.ino()
                    && st.st_dev as i64 == self.dev()
                    && (st.st_birthtime, st.st_birthtime_nsec) == parked.birthtime =>
            {
                Ok(fd)
            }
            _ => Err(crate::errno::linux::ESTALE),
        }
    }

    /// Reopens a parked inode and installs the descriptor, making it
    /// resident. The sweep's other half: parking makes room, promotion
    /// spends it on something the guest has touched since the hand last
    /// came round.
    fn promote(&self) -> bool {
        if !self.may_hold() {
            return false;
        }
        let mut slot = self.fd.write().expect("inode slot poisoned");
        if slot.is_some() {
            return false;
        }
        let Some(parked) = self.parked_at.lock().expect("parked path poisoned").clone() else {
            return false;
        };
        // Counted as tried, so that a promotion whose directory has gone
        // is not read as a request's revival.
        self.census.promotions.fetch_add(1, Ordering::Relaxed);
        let Ok(fd) = self.reopen(&parked) else {
            return false;
        };
        self.held.store(true, Ordering::Relaxed);
        self.count_resident();
        *slot = Some(Arc::new(fd));
        true
    }

    /// Closes the descriptor, remembering where it was.
    ///
    /// Refuses for anything that could not be found again: a file with no
    /// remaining links has no path, and its descriptor is the only way the
    /// guest's open handle on it keeps working.
    fn park(&self) -> bool {
        let Some(fd) = self.fd.read().expect("inode slot poisoned").clone() else {
            return false;
        };
        let birthtime = match crate::sys::stat_fd(fd.as_raw_fd()) {
            Ok(st) if st.st_nlink > 0 => (st.st_birthtime, st.st_birthtime_nsec),
            _ => return false,
        };
        let Ok(path) = crate::sys::path_of(fd.as_raw_fd()) else {
            return false;
        };
        drop(fd);
        let mut slot = self.fd.write().expect("inode slot poisoned");
        if slot.is_none() {
            return false;
        }
        *self.parked_at.lock().expect("parked path poisoned") = Some(Parked { path, birthtime });
        *slot = None;
        self.held.store(false, Ordering::Relaxed);
        self.uncount_resident();
        true
    }

    /// Whether this inode is still the file those numbers name.
    ///
    /// It is not enough to have matched on `(dev, ino)` once. APFS reuses inode
    /// numbers, and briskly: a package install deletes tens of thousands of
    /// temporary files and the numbers come straight back. A map keyed on those
    /// numbers alone will therefore hand out the *old* file's nodeid for a
    /// brand-new file — and since the guest keys its own inode cache on the
    /// nodeid, two unrelated files become one file inside the VM. That is not a
    /// performance bug; `cp -a` of a package tree fails outright because it
    /// concludes half the files are hard links to each other, and anything that
    /// did not check would read the wrong contents.
    ///
    /// The descriptor is what settles it: it still points at whatever it was
    /// opened on, so if that file has been unlinked its link count is zero, and
    /// if the number now belongs to something else the numbers no longer match.
    /// The birth time this inode was registered with, if its volume needs one.
    pub fn born(&self) -> Option<(i64, i64)> {
        *self.born.lock().expect("birth time poisoned")
    }

    /// Records the file's birth time: when it is registered, and again after
    /// a change of its times, which moves it back if the new modification
    /// time is the earlier (macOS does so on every volume).
    pub fn set_born(&self, born: Option<(i64, i64)>) {
        if born.is_some() {
            *self.born.lock().expect("birth time poisoned") = born;
        }
    }

    /// Whether this inode is the file now at `(dev, ino)` born at `born`: the
    /// numbers alone, where a volume's numbers identify a file, and the birth
    /// time too where they do not.
    fn is_file(&self, dev: i64, ino: u64, born: Option<(i64, i64)>) -> bool {
        let same_birth = match (born, self.born()) {
            (Some(theirs), Some(ours)) => theirs == ours,
            _ => true,
        };
        same_birth && self.still_is(dev, ino)
    }

    fn still_is(&self, dev: i64, ino: u64) -> bool {
        // A parked file with a place is checked by its name: one fstatat
        // against the parent's descriptor, with the birth time recorded at
        // parking as the tiebreak against a reused inode number. Reviving it
        // to fstat it was an open, an fstat and a close — and a listing
        // asks this of every entry, so a readdirplus of a package directory
        // was reviving every file a clone had just made: two hundred
        // thousand opens across three installs, on either machine.
        if self.fd.read().expect("inode slot poisoned").is_none()
            && let Some((parent, name)) = self.place()
            && let Some(parked) = self.parked_at.lock().expect("parked path poisoned").clone()
            && let Ok((dir, at)) = parent.at(&name)
            && let Ok(st) = crate::sys::stat_at(dir.raw_fd(), &at)
            && st.st_nlink > 0
            && st.st_ino == ino
            && st.st_dev as i64 == dev
            && (st.st_birthtime, st.st_birthtime_nsec) == parked.birthtime
        {
            return true;
        }
        // The name did not answer for it — a rename of its own or an
        // ancestor's still queued, say — and only the inode itself can.
        let reference = match self.reference() {
            Ok(reference) => reference,
            Err(errno) => {
                tracing::debug!(
                    id = self.id(),
                    errno,
                    pending = self.is_pending(),
                    dev,
                    ino,
                    "no reference; identity retired"
                );
                return false;
            }
        };
        match crate::sys::stat_fd(reference.raw_fd()) {
            Ok(st) => {
                let same = st.st_nlink > 0 && st.st_ino == ino && st.st_dev as i64 == dev;
                if !same {
                    tracing::debug!(
                        id = self.id(),
                        nlink = st.st_nlink,
                        have_ino = st.st_ino,
                        ino,
                        "numbers moved; identity retired"
                    );
                }
                same
            }
            Err(errno) => {
                tracing::debug!(id = self.id(), errno, "stat failed; identity retired");
                false
            }
        }
    }
}

/// A directory's contents, as one immutable list.
///
/// Not a stream. A FUSE readdir offset has to mean the same thing to whoever
/// presents it, whenever they present it, and the only offset with that
/// property is an index into a list that does not move — see the note on
/// [`crate::sys::Dir`] for what the alternative does to `cp -a`.
///
/// Reading the whole directory up front also happens to be faster: one pass
/// instead of a seek per page, and every page after the first is free.
pub struct OpenDir {
    /// Which directory this lists. READDIRPLUS has to look each entry up under
    /// the right parent, and a list of names cannot be asked where it came
    /// from.
    pub nodeid: u64,
    /// Refilled whenever a caller starts again from the beginning, which is
    /// what makes a listing see changes at all.
    pub entries: Mutex<Vec<crate::sys::DirEntry>>,
    /// Whether the guest has read this listing to its end. Until it has,
    /// the listing is a snapshot the guest is paging through by index and
    /// must not be evicted: rebuilt at a non-zero offset, after the guest's
    /// own unlinks have removed names from the front, it is a shorter list
    /// resumed at the old index — and the entries that fall in the gap are
    /// never shown. `rm -rf` on a large tree visits thousands of directories
    /// while an ancestor's listing is still open, which is how a bounded
    /// cache came to evict exactly the one that mattered.
    pub complete: std::sync::atomic::AtomicBool,
}

/// An open regular file.
pub struct OpenFile {
    pub fd: OwnedFd,
    /// Whether the descriptor can be read through. False only for a guest
    /// write-only open kept for the apply queue; a read must not be handed
    /// a descriptor that will EBADF.
    pub readable: bool,
    /// Whether the descriptor can be written through.
    ///
    /// Only meaningful for the descriptors the server opens on its own
    /// initiative, once the guest has stopped telling it about opens: those
    /// start read-only and are upgraded on the first write, because most files
    /// are only ever read and a read-write open of a read-only file fails.
    pub writable: bool,
}

/// How many independent locks the tables are split across.
///
/// Sixteen workers all take these on every request, and one mutex per table
/// makes the whole server as parallel as one thread. Measured on a package
/// install, an uncontended `RELEASE` — a map removal and a `close` — was taking
/// twenty microseconds, which is an order of magnitude more than the work in
/// it. Sharding is the cheapest fix that does not change the interface.
const SHARDS: usize = 16;

/// Which identity shard a host inode number belongs to.
///
/// Keyed on the inode rather than the pair, because the device is the same for
/// every file on a share and mixing it in would only cost an instruction. APFS
/// hands out inode numbers sequentially, so the low bits spread on their own.
fn identity_shard(ino: u64) -> usize {
    (ino as usize) % SHARDS
}

fn shard(key: u64) -> usize {
    // The keys are consecutive counters, so the low bits are already uniform
    // and a hash would be pure cost.
    (key as usize) % SHARDS
}

/// Every inode and open handle the guest currently holds.
/// Revivals of parked inodes since start: each is an open the workload did
/// not ask for. Diagnostics, printed with the share's stats.
pub static REOPENS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub struct Registry {
    /// Sharded by `nodeid`.
    by_id: [Mutex<HashMap<u64, Arc<Inode>>>; SHARDS],
    /// Host identity to `nodeid`, so a second path to the same file resolves to
    /// the same inode rather than a second one with its own descriptor.
    ///
    /// Sharded, and it has to be. `insert` holds the write side across an
    /// `fstat` — it must, because deciding whether an existing entry still
    /// names this file is what that syscall is for — so one lock here is one
    /// lock every thread creating a file queues behind. Measured on a package
    /// install, a create costs 26 microseconds on one thread and 39 under
    /// sixteen, and the difference is this.
    by_identity: [RwLock<HashMap<(i64, u64), u64>>; SHARDS],
    /// Volumes whose numbers do not identify a file alone, where a birth time
    /// is part of a file's identity ([`Registry::identified`]): network
    /// shares, as the server learns them.
    by_birth: RwLock<std::collections::HashSet<i64>>,
    next_id: AtomicU64,
    /// How many metadata descriptors the inode table is holding open.
    ///
    /// Shared with every inode, which is the only arrangement that stays
    /// honest: each of the four edges that moves it — construction, parking,
    /// reviving, dropping — belongs to an inode and adjusts it there.
    census: Arc<Census>,
    /// The pool this share counts into. An apply job that finds the Mac's
    /// file table full reaches every share through it, not only this one.
    pool: Pool,
    /// Which shard the hand is on, so successive sweeps cover all of them.
    sweep: AtomicUsize,
    /// When the descriptor pressure was last reported.
    reported: Mutex<std::time::Instant>,
    /// Every live nodeid, in the order the hand will consider it.
    ///
    /// A clock needs somewhere to point, and a hash map is the wrong shape for
    /// it: there is no cursor into one that survives an insert, so every sweep
    /// has to start at the beginning and read its way in. That is fine for a
    /// few thousand inodes and quadratic for a few hundred thousand.
    ///
    /// So the hand is its own queue. An id is pushed when its inode is made,
    /// popped when the hand reaches it, and pushed back behind everything
    /// else. An id whose inode the guest has forgotten is simply not put back,
    /// which is the whole of the cleanup.
    hands: [Mutex<VecDeque<u64>>; SHARDS],
    /// The count at which a full pass last found nothing to park.
    ///
    /// Hysteresis, and the difference between degrading and collapsing. A
    /// share whose whole working set is hot has nothing to give, and asking it
    /// again on the very next insert costs a sweep of every shard for the same
    /// answer. So after a fruitless pass the question is not re-asked until the
    /// count has grown a little further — and only while the drift is still
    /// inside the slack, because past that a wasted sweep is cheaper than
    /// EMFILE.
    quiet_until: AtomicUsize,
    /// Whether a thread is already in the forced phase of a sweep, so the
    /// others go back to work instead of queueing up to park the same inodes.
    forcing: AtomicBool,
    /// When the registry was built, so times can be atomics of elapsed millis.
    born: std::time::Instant,
    /// Elapsed millis at the last over-budget sweep.
    last_sweep: AtomicUsize,
    /// How far above the budget the red line sits. Fixed when the share is
    /// built; [`Registry::red_line`] moves with a relief's lower budget.
    red_headroom: usize,
    /// See [`Registry::on_forget`].
    forgotten: std::sync::OnceLock<Box<dyn Fn(u64) + Send + Sync>>,
}

impl Registry {
    /// Descriptors the registry holds open right now. Diagnostics.
    pub fn descriptors(&self) -> usize {
        self.census.descriptors()
    }

    /// Builds a registry whose root is `root_fd`, with a budget of its own.
    pub fn new(root_fd: OwnedFd, dev: i64, ino: u64) -> Registry {
        Registry::in_pool(root_fd, dev, ino, &Pool::default())
    }

    /// Builds a registry whose root is `root_fd`, counting its descriptors
    /// into `pool` with the process's other shares.
    pub fn in_pool(root_fd: OwnedFd, dev: i64, ino: u64, pool: &Pool) -> Registry {
        // The root is never forgotten: the kernel does not FORGET nodeid 1, and
        // a count that could reach zero would let a buggy guest drop it and
        // take the whole mount with it.
        let census = Arc::new(Census {
            descriptors: pool.descriptors.clone(),
            remotes: pool.remotes.clone(),
            reopens: pool.reopens.clone(),
            promotions: pool.promotions.clone(),
            dir_reopens: pool.dir_reopens.clone(),
            squeeze: pool.squeeze.clone(),
            ..Census::default()
        });
        census.budget.store(descriptor_budget(), Ordering::Relaxed);
        let root = Arc::new(Inode::new(
            root_fd,
            dev,
            ino,
            true,
            false,
            u64::MAX,
            census.clone(),
        ));
        let by_id: [Mutex<HashMap<u64, Arc<Inode>>>; SHARDS] =
            std::array::from_fn(|_| Mutex::new(HashMap::new()));
        root.id.store(ROOT_ID, Ordering::Relaxed);
        by_id[shard(ROOT_ID)]
            .lock()
            .expect("inode table poisoned")
            .insert(ROOT_ID, root);
        let by_identity: [RwLock<HashMap<(i64, u64), u64>>; SHARDS] =
            std::array::from_fn(|_| RwLock::new(HashMap::new()));
        by_identity[identity_shard(ino)]
            .write()
            .expect("identity table poisoned")
            .insert((dev, ino), ROOT_ID);
        Registry {
            by_id,
            by_identity,
            by_birth: RwLock::new(std::collections::HashSet::new()),
            next_id: AtomicU64::new(ROOT_ID + 1),
            census,
            pool: pool.clone(),
            sweep: AtomicUsize::new(0),
            reported: Mutex::new(std::time::Instant::now()),
            hands: std::array::from_fn(|_| Mutex::new(VecDeque::new())),
            quiet_until: AtomicUsize::new(0),
            forcing: AtomicBool::new(false),
            born: std::time::Instant::now(),
            last_sweep: AtomicUsize::new(0),
            red_headroom: descriptor_red_headroom(),
            forgotten: std::sync::OnceLock::new(),
        }
    }

    /// Calls `forgotten` with the id of every inode the registry drops,
    /// whichever path drops it, so that what else is held for it goes too.
    /// The open cache is the reason: an inode a job bound after the guest
    /// had forgotten it is dropped by the job, and its open file with it.
    pub fn on_forget(&self, forgotten: Box<dyn Fn(u64) + Send + Sync>) {
        let _ = self.forgotten.set(forgotten);
    }

    /// Whether the guest holds no inode but the root: nothing below the
    /// root's own entries can be cached in it.
    pub fn knows_only_the_root(&self) -> bool {
        self.census.inodes() <= 1
    }

    pub fn get(&self, id: u64) -> Option<Arc<Inode>> {
        self.by_id[shard(id)]
            .lock()
            .expect("inode table poisoned")
            .get(&id)
            .cloned()
    }

    /// Parks every inode on `dev` but the root, calling `evicted` with each
    /// one's id first so that whatever else holds it open can let go too.
    /// Returns how many descriptors it closed. An unlinked file the guest
    /// still has open cannot be parked, having no path to come back by.
    pub fn release_device(&self, dev: i64, evicted: impl FnMut(u64)) -> usize {
        self.release_where(|inode| inode.dev() == dev, evicted)
    }

    /// The share's part of a relief when the Mac's file table is full:
    /// every descriptor it holds idle is parked, as
    /// [`Registry::release_device`] parks a volume's, under the budget the
    /// pool has just lowered ([`Squeeze`]). Returns how many descriptors that
    /// closed.
    ///
    /// Parking everything is the blunt answer, and the right one for a table
    /// that is full now: a parked file costs one reopen when it is next used,
    /// and an `ENFILE` costs the workload its open. The lower budget is what
    /// stops the share filling the table again before it has room.
    pub fn relieve_system(&self, evicted: impl FnMut(u64)) -> usize {
        self.quiet_until.store(0, Ordering::Relaxed);
        self.release_where(|_| true, evicted)
    }

    /// Parks every inode but the root that `wanted` picks, calling `evicted`
    /// with each one's id first. Returns how many descriptors it closed.
    fn release_where(
        &self,
        wanted: impl Fn(&Inode) -> bool,
        mut evicted: impl FnMut(u64),
    ) -> usize {
        let mut closed = 0;
        for shard in &self.by_id {
            let inodes: Vec<Arc<Inode>> = shard
                .lock()
                .expect("inode table poisoned")
                .iter()
                .filter(|(id, inode)| **id != ROOT_ID && wanted(inode))
                .map(|(_, inode)| inode.clone())
                .collect();
            for inode in inodes {
                evicted(inode.id());
                if inode.held.load(Ordering::Relaxed) && inode.park() {
                    closed += 1;
                }
            }
        }
        closed
    }

    /// How many descriptors the share may hold before parking the cold ones.
    /// Held in the census, where an inode reviving itself can read it, and
    /// lowered while the Mac's file table is short of room ([`Squeeze`]).
    fn budget(&self) -> usize {
        self.census.budget()
    }

    /// The count above which a sweep may no longer be deferred.
    ///
    /// Between the budget and this line, sweeps are rate-limited and the count
    /// breathes: a working set genuinely hotter and larger than the budget is
    /// a fact, and holding the line by sweeping on every request turns a
    /// ten-second install into ten minutes of parking the same inodes. Past
    /// the line, the ceiling is near and EMFILE is worse than any stall.
    fn red_line(&self) -> usize {
        self.budget() + self.red_headroom
    }

    /// Counts a lookup of an inode we already hold, if we hold it.
    ///
    /// The point is the descriptor that is *not* opened: a LOOKUP of a path the
    /// guest has seen before would otherwise cost an `openat` every time, and a
    /// package install looks up the same few thousand directories tens of
    /// thousands of times.
    /// Whether files on `dev` are told apart by their birth time as well as
    /// their numbers: set for a network share as it is learned.
    pub fn identify_by_birth(&self, dev: i64, by_birth: bool) {
        let mut devs = self.by_birth.write().expect("birth volumes poisoned");
        if by_birth {
            devs.insert(dev);
        } else {
            devs.remove(&dev);
        }
    }

    /// Records whether `dev` is a network volume, whose descriptors are
    /// handles on its server ([`crate::remote`]). Inodes made from here on
    /// hold descriptors there as its allowance says.
    pub fn remote_volume(&self, dev: i64, remote: bool) {
        self.census.remotes.set(dev, remote);
    }

    /// The network volume `dev` is, if it is one.
    pub fn remote(&self, dev: i64) -> Option<Arc<crate::remote::Remote>> {
        self.census.remotes.get(dev)
    }

    /// Whether a new inode on `dev` would be parked the moment it was
    /// bound: always for a file, which holds no descriptor (`may_hold`); for
    /// a directory when the share is at its budget, or `dev` is a network
    /// volume without room for another.
    pub fn parks_new(&self, dev: i64, is_dir: bool) -> bool {
        !is_dir
            || self.at_budget()
            || self
                .census
                .remotes
                .get(dev)
                .is_some_and(|remote| !remote.room())
    }

    /// Whether files on `dev` are told apart by birth time as well.
    pub fn identifies_by_birth(&self, dev: i64) -> bool {
        self.by_birth
            .read()
            .expect("birth volumes poisoned")
            .contains(&dev)
    }

    /// Moves an inode to the numbers its file has after a rename, on a volume
    /// that numbers a file by its name ([`Registry::identified`]). Renamed
    /// there, a file takes the numbers of its new name, which the next lookup
    /// of that name asks for; still under its old ones, it was not found, and
    /// was opened again as another file, through a second vnode that had not
    /// seen the first one's writes: a file written and renamed over another
    /// read back empty, as Postgres's `pg_internal.init` did (#69). Whatever
    /// held the new numbers loses them, and stays for whoever holds it.
    pub fn renumber(&self, id: u64, dev: i64, ino: u64, birthtime: Option<(i64, i64)>) {
        if !self.identifies_by_birth(dev) {
            return;
        }
        let Some(inode) = self.get(id) else {
            return;
        };
        let old = inode.ino();
        if old != ino {
            // One shard at a time: the two may differ, and `insert` takes them
            // one at a time too.
            {
                let mut identity = self.by_identity[identity_shard(old)]
                    .write()
                    .expect("identity table poisoned");
                if identity.get(&(dev, old)) == Some(&id) {
                    identity.remove(&(dev, old));
                }
            }
            inode.ino.store(ino, Ordering::Relaxed);
            self.by_identity[identity_shard(ino)]
                .write()
                .expect("identity table poisoned")
                .insert((dev, ino), id);
        }
        inode.set_born(self.born_on(dev, birthtime));
    }

    /// A birth time from a stat, where its volume needs one.
    fn born_on(&self, dev: i64, birthtime: Option<(i64, i64)>) -> Option<(i64, i64)> {
        birthtime.filter(|_| {
            self.by_birth
                .read()
                .expect("birth volumes poisoned")
                .contains(&dev)
        })
    }

    pub fn relookup(&self, dev: i64, ino: u64, birthtime: Option<(i64, i64)>) -> Option<u64> {
        let born = self.born_on(dev, birthtime);
        let id = *self.by_identity[identity_shard(ino)]
            .read()
            .expect("identity table poisoned")
            .get(&(dev, ino))?;
        let inode = self.by_id[shard(id)]
            .lock()
            .expect("inode table poisoned")
            .get(&id)
            .cloned()?;
        if !inode.is_file(dev, ino, born) {
            self.retire_identity(id, dev, ino);
            return None;
        }
        let mut lookups = inode.lookups.lock().expect("lookup count poisoned");
        *lookups = lookups.saturating_add(1);
        Some(id)
    }

    /// The inode these numbers name, if it is still the one they name.
    ///
    /// For the server's own use, so it counts no lookup. `nodeid_for` would
    /// answer with whatever the identity map holds, and APFS reuses inode
    /// numbers briskly: a directory removed and made again under the same
    /// name got its predecessor's inode object back — one whose promised
    /// removals were somebody else's — and `rm -rf` of a tree the guest had
    /// just made was refused ENOTEMPTY, on a host slow enough for the reuse
    /// to land inside the window.
    ///
    /// `born` is the birth time of the file found at the numbers, given where
    /// the numbers name a place rather than a file: an SMB share whose server
    /// offers no file ids (Samba's default with `fruit`) has macOS number
    /// every file by its name, so a file made again under a name, or renamed
    /// over one, has the numbers of the file it replaced, and a descriptor on
    /// that one still answers to them after it is gone. Postgres replaces its
    /// catalog's cache file so, and read the old one back: "cache lookup
    /// failed for index 2662" on its next connection (#69).
    pub fn identified(
        &self,
        dev: i64,
        ino: u64,
        birthtime: Option<(i64, i64)>,
    ) -> Option<Arc<Inode>> {
        let born = self.born_on(dev, birthtime);
        let id = *self.by_identity[identity_shard(ino)]
            .read()
            .expect("identity table poisoned")
            .get(&(dev, ino))?;
        let inode = self.by_id[shard(id)]
            .lock()
            .expect("inode table poisoned")
            .get(&id)
            .cloned()?;
        if !inode.is_file(dev, ino, born) {
            self.retire_identity(id, dev, ino);
            return None;
        }
        Some(inode)
    }

    /// A reply named this nodeid outside the usual paths: count it, so the
    /// kernel's FORGET total and ours agree.
    ///
    /// Whether it was: an inode already released is not brought back by it,
    /// and a reply must not name it.
    pub fn count_lookup(&self, id: u64) -> bool {
        let table = self.by_id[shard(id)].lock().expect("inode table poisoned");
        let Some(inode) = table.get(&id) else {
            return false;
        };
        let mut lookups = inode.lookups.lock().expect("lookup count poisoned");
        *lookups = lookups.saturating_add(1);
        true
    }

    /// The nodeid for a host identity, without counting it as a lookup.
    ///
    /// For the watcher, which needs to know whether the guest has ever heard of
    /// something before it bothers telling it to forget.
    pub fn nodeid_for(&self, dev: i64, ino: u64) -> Option<u64> {
        self.by_identity[identity_shard(ino)]
            .read()
            .expect("identity table poisoned")
            .get(&(dev, ino))
            .copied()
    }

    /// Stops a nodeid answering to a pair of numbers, without destroying it.
    ///
    /// The inode itself stays: the guest may still be holding that nodeid for a
    /// file it has open and unlinked, and that file must keep working. What has
    /// to go is only the claim that those numbers *mean* this inode, so that
    /// whatever holds them now gets an identity of its own.
    fn retire_identity(&self, id: u64, dev: i64, ino: u64) {
        let _writer = self.by_identity[identity_shard(ino)]
            .write()
            .map(|mut map| {
                if map.get(&(dev, ino)) == Some(&id) {
                    map.remove(&(dev, ino));
                }
            });
    }

    /// Records an inode the guest is about to be told about, and counts the
    /// telling.
    ///
    /// `fd` is only installed if this is a new inode; otherwise it is dropped
    /// and the existing descriptor kept, which is what keeps one file to one
    /// descriptor however many names it has.
    pub fn insert(
        &self,
        fd: OwnedFd,
        dev: i64,
        ino: u64,
        is_dir: bool,
        is_symlink: bool,
        birthtime: Option<(i64, i64)>,
    ) -> u64 {
        let born = self.born_on(dev, birthtime);
        // Two threads can miss `relookup` for the same file at once; the
        // identity map is the arbiter, and the loser's descriptor is dropped.
        let mut identity = self.by_identity[identity_shard(ino)]
            .write()
            .expect("identity table poisoned");
        if let Some(&id) = identity.get(&(dev, ino)) {
            // Someone installed it between our caller's miss and this lock.
            // Their entry wins if it is still the file these numbers name; if
            // it is not, it is a stale claim on a reused inode number and it
            // is replaced below rather than reused.
            let existing = self.by_id[shard(id)]
                .lock()
                .expect("inode table poisoned")
                .get(&id)
                .cloned();
            if let Some(inode) = existing
                && inode.is_file(dev, ino, born)
            {
                let mut lookups = inode.lookups.lock().expect("lookup count poisoned");
                *lookups = lookups.saturating_add(1);
                return id;
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        identity.insert((dev, ino), id);
        drop(identity);
        let inode = Arc::new(Inode::new(
            fd,
            dev,
            ino,
            is_dir,
            is_symlink,
            1,
            self.census.clone(),
        ));
        inode.set_born(born);
        inode.id.store(id, Ordering::Relaxed);
        // Admission control, and the difference between degrading and
        // seizing. A full share used to admit the newcomer and lean on the
        // sweep to evict something — but the sweep finds the few thousand
        // held descriptors by walking a hand that lists EVERY live inode,
        // and an insert storm at the ceiling (cp -a of a big tree on a
        // stock Mac) ran that walk per insert: quadratic, hours, and
        // indistinguishable from a hang. A newcomer to a full share is
        // parked on arrival instead — one close(), no walk — and revives
        // transiently on use like anything else parked. Inserts can no
        // longer push the count past the budget at all; the paced sweep is
        // left with only its real job, keeping the RESIDENT set the
        // recently-used one.
        if self.census.descriptors() > self.budget() || !inode.may_hold() {
            let _ = inode.park();
        }
        self.by_id[shard(id)]
            .lock()
            .expect("inode table poisoned")
            .insert(id, inode);
        self.hands[shard(id)]
            .lock()
            .expect("reclaim hand poisoned")
            .push_back(id);
        self.reclaim_if_over_budget();
        id
    }

    /// Applies a FORGET.
    ///
    /// The inode is dropped from the table when its count reaches zero, but any
    /// operation still in flight holds an `Arc` and keeps the descriptor alive
    /// until it finishes — which is why the worker pool needs no ordering
    /// guarantee between FORGET and everything else.
    /// Registers an inode for a file that does not exist yet.
    ///
    /// The identity is provisional — a number from a range no real device
    /// uses — and the entry deliberately stays out of the identity map: there
    /// is no host identity to claim until [`Registry::bind_pending`].
    pub fn insert_pending(
        &self,
        dev: i64,
        meta: PendingMeta,
        kind: PendingKind,
    ) -> (u64, Arc<Inode>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let inode = Arc::new(Inode::new_pending(
            dev,
            PROVISIONAL_INO | id,
            meta,
            kind,
            self.census.clone(),
        ));
        inode.id.store(id, Ordering::Relaxed);
        self.by_id[shard(id)]
            .lock()
            .expect("inode table poisoned")
            .insert(id, inode.clone());
        (id, inode)
    }

    /// A file the host has and the guest has not yet named, registered
    /// parked: no descriptor, found by identity when the guest looks it up.
    /// Zero lookups until then, as any file the guest has not named.
    pub fn insert_parked(&self, dev: i64, ino: u64, birthtime: (i64, i64)) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let meta = PendingMeta {
            mode: libc::S_IFREG as u32 | 0o644,
            born: (0, 0),
            atime: (0, 0),
            mtime: (0, 0),
        };
        let inode = Arc::new(Inode::new_pending(
            dev,
            PROVISIONAL_INO | id,
            meta,
            PendingKind::File,
            self.census.clone(),
        ));
        inode.id.store(id, Ordering::Relaxed);
        // Born with the one lookup a create's reply owes; this one is owed
        // none until a reply names it.
        *inode.lookups.lock().expect("lookup count poisoned") = 0;
        inode.bind_parked(dev, ino, birthtime);
        inode.set_born(self.born_on(dev, Some(birthtime)));
        self.by_id[shard(id)]
            .lock()
            .expect("inode table poisoned")
            .insert(id, inode);
        self.claim_identity(id, dev, ino);
        id
    }

    /// The reply a pending inode was born for names no nodeid — a clone's
    /// reply is a size — so the lookup it was born with is not owed. The
    /// guest's own lookup of the name is what will count, and what its
    /// FORGET will pay back; born with one too many, every file pnpm
    /// imported stayed in the registry forever: sixty thousand an install,
    /// and a server that got slower with each one.
    pub fn unname(&self, id: u64) {
        if let Some(inode) = self.get(id) {
            let mut lookups = inode.lookups.lock().expect("lookup count poisoned");
            *lookups = lookups.saturating_sub(1);
        }
    }

    /// The apply queue performed a pending create: bind the real identity.
    ///
    /// The identity map only gains the entry if the guest still knows the
    /// nodeid — a FORGET may have raced the apply — and if no other entry
    /// claimed these numbers first, which the same lock arbitration as
    /// [`Registry::insert`] settles.
    pub fn bind_pending(
        &self,
        id: u64,
        inode: &Arc<Inode>,
        fd: OwnedFd,
        dev: i64,
        ino: u64,
        birthtime: Option<(i64, i64)>,
    ) {
        inode.bind(fd, dev, ino);
        inode.set_born(self.born_on(dev, birthtime));
        // The same admission control as `insert`: a bind must not push the
        // descriptor count past the budget, or a create storm larger than the
        // budget outruns the sweep and climbs to the kernel's ceiling. A file
        // holds nothing at all (`may_hold`).
        if self.census.descriptors() > self.budget() || !inode.may_hold() {
            let _ = inode.park();
        }
        self.claim_identity(id, dev, ino);
        // After, not inside: `claim_identity` holds the identity table's
        // lock, which `forget` needs.
        self.release_if_unwanted(id);
    }

    /// [`Registry::bind_pending`] without a descriptor: see
    /// [`Inode::bind_parked`].
    pub fn bind_pending_parked(
        &self,
        id: u64,
        inode: &Arc<Inode>,
        dev: i64,
        ino: u64,
        birthtime: (i64, i64),
    ) {
        inode.bind_parked(dev, ino, birthtime);
        inode.set_born(self.born_on(dev, Some(birthtime)));
        self.claim_identity(id, dev, ino);
        self.release_if_unwanted(id);
    }

    /// Drops an inode the guest has forgotten, once it is no longer a
    /// promise: the other half of `forget`'s exception for pending inodes.
    pub fn release_if_unwanted(&self, id: u64) {
        let unwanted = self.by_id[shard(id)]
            .lock()
            .expect("inode table poisoned")
            .get(&id)
            .is_some_and(|inode| {
                !inode.is_pending()
                    && !inode.has_promises()
                    && !inode.is_promised()
                    && *inode.lookups.lock().expect("lookup count poisoned") == 0
            });
        if unwanted {
            self.forget(id, 0);
        }
    }

    fn claim_identity(&self, id: u64, dev: i64, ino: u64) {
        let claimant = self.by_id[shard(id)]
            .lock()
            .expect("inode table poisoned")
            .get(&id)
            .cloned();
        let Some(claimant) = claimant else {
            return;
        };
        // An occupant that is no longer that identity gives up the slot.
        // APFS recycles inode numbers briskly: a directory removed and made
        // again gets its old number back while the registry still holds the
        // old inode for the promises queued under it, and a claim refused
        // on its account left the map pointing at a corpse — the next lookup
        // checked it, retired it, and minted a third inode for the one
        // directory (`a_forgotten_directory_with_promises_is_found_again_as_itself`,
        // once in forty rounds on a fast machine). Checked before the write
        // lock, since `still_is` may take the inode table, which `forget`
        // takes before this one.
        let occupant = self.by_identity[identity_shard(ino)]
            .read()
            .expect("identity table poisoned")
            .get(&(dev, ino))
            .copied()
            .filter(|other| *other != id);
        let stale_occupant = occupant.filter(|other| {
            let inode = self.by_id[shard(*other)]
                .lock()
                .expect("inode table poisoned")
                .get(other)
                .cloned();
            inode.is_none_or(|inode| !inode.is_file(dev, ino, claimant.born()))
        });
        let mut identity = self.by_identity[identity_shard(ino)]
            .write()
            .expect("identity table poisoned");
        match identity.entry((dev, ino)) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(id);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) if *slot.get() != id => {
                if Some(*slot.get()) == stale_occupant {
                    slot.insert(id);
                } else {
                    // Two inodes for one file: the guest was told this id,
                    // the server will resolve the other. Loud, because every
                    // path that let it happen was a bug (`Server::entry_from`).
                    tracing::warn!(
                        id,
                        other = *slot.get(),
                        dev,
                        ino,
                        "a pending inode's identity was already claimed"
                    );
                }
            }
            _ => {}
        }
        // Enrolled in the sweep's rotation, and the reclaim given its turn,
        // exactly as `insert` does. Every inode born pending — a create, a
        // clone, a directory — skipped both, so a tree made through the
        // queue was invisible to the sweep: it examined its few thousand
        // enrolled inodes, parked nothing, and the share sat over budget
        // with every directory revived by path on every operation. The
        // removal of a tree after a copy ran at a third of its speed.
        self.hands[shard(id)]
            .lock()
            .expect("reclaim hand poisoned")
            .push_back(id);
        self.reclaim_if_over_budget();
    }

    pub fn forget(&self, id: u64, count: u64) {
        if id == ROOT_ID {
            return;
        }
        let mut table = self.by_id[shard(id)].lock().expect("inode table poisoned");
        let Some(inode) = table.get(&id) else {
            return;
        };
        let remaining = {
            let mut lookups = inode.lookups.lock().expect("lookup count poisoned");
            *lookups = lookups.saturating_sub(count);
            *lookups
        };
        if remaining > 0 {
            return;
        }
        // A promise outlives the guest's memory of it. The kernel may drop
        // a nodeid it was just given — a dentry re-validated and replaced
        // before its mkdir job has run — and the parent still lists the name
        // as a pending child under this id. Dropping the inode here made the
        // next lookup of that name find a promise it could not resolve, fall
        // through to the host, and answer ENOENT for a directory whose mkdir
        // had been acknowledged: `mkdir d && touch d/f` failed on an M1 in
        // four runs of four. The job that binds it releases it if nothing
        // has looked it up again by then (`release_if_unwanted`).
        if inode.is_pending() || inode.has_promises() {
            return;
        }
        // Marked before it is checked, so a job keeping the last promise in
        // between finds the mark and finishes this forget itself.
        inode.forget_deferred.store(true, Ordering::Release);
        if inode.is_promised() {
            return;
        }
        inode.forget_deferred.store(false, Ordering::Release);
        let identity = (inode.dev(), inode.ino());
        let forwarded = inode.forwarded();
        table.remove(&id);
        drop(table);
        if let Some(forgotten) = self.forgotten.get() {
            forgotten(id);
        }

        {
            let mut map = self.by_identity[identity_shard(identity.1)]
                .write()
                .expect("identity table poisoned");
            // Only unmap the identity if it still points at us: a file removed
            // and recreated could have reused the inode number and repointed
            // it.
            if map.get(&identity) == Some(&id) {
                map.remove(&identity);
            }
        }
        // A clone's replacement was kept alive on this inode's behalf — the
        // guest never looked it up itself. Released once no lock is held,
        // since the replacement may share this shard.
        if let Some(next) = forwarded {
            self.forget(next, 1);
        }
    }

    /// Parks cold inodes until the descriptor count is back under budget.
    ///
    /// A clock, not an LRU. Keeping a true recency order would mean a global
    /// list every lookup has to move an entry in, which is exactly the kind of
    /// shared write the sharded tables exist to avoid. A reference bit costs a
    /// relaxed store on use and one pass to read, and the two agree about
    /// which inodes are cold — which is all the decision needs.
    ///
    /// Sweeping is bounded: one pass over every shard, parking whatever it
    /// finds cold and clearing the bit on the rest. If that is not enough the
    /// next insert sweeps again, and the second pass sees the bits the first
    /// one cleared. Refusing to loop here is what stops a share whose inodes
    /// are genuinely all hot from spinning instead of running.
    /// Cheap when under budget — one atomic load — so it is called on every
    /// request as well as every insert: a revival storm holds no inserts, and
    /// reclaim that only ran on insert let one climb to the ceiling unchecked.
    pub(crate) fn reclaim_if_over_budget(&self) {
        let open = self.census.descriptors();
        // Strictly under, not at: admission control parks newcomers the
        // moment the budget fills, so a busy share sits exactly AT budget —
        // and that is when the paced sweep has its real work, rotating
        // residency toward what is actually being touched.
        if open < self.budget() {
            return;
        }
        // Between the budget and the red line, sweeps are paced, not
        // per-request: a working set larger than the budget revives inodes as
        // fast as they are parked, and a sweep per request is how a correct
        // bound becomes a ten-minute install. Ten sweeps a second keeps the
        // count breathing inside the headroom for a fraction of a percent of
        // the machine; at the red line every request sweeps, because the next
        // stop after the headroom is the kernel's ceiling.
        if open < self.red_line() {
            let now = self.born.elapsed().as_millis() as usize;
            let last = self.last_sweep.load(Ordering::Relaxed);
            if now.saturating_sub(last) < SWEEP_EVERY_MS
                || self
                    .last_sweep
                    .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                    .is_err()
            {
                return;
            }
        }
        let slack = (self.budget() / SWEEP_SLACK_DIVISOR).max(64);
        if open <= self.budget() + slack && open < self.quiet_until.load(Ordering::Relaxed) {
            return;
        }
        let target = self.budget() - self.budget() / 8;
        let mut examined = 0usize;
        let mut parked_total = 0usize;
        let mut promoted_total = 0usize;
        // Why the pass skipped what it saw: the numbers that say whether a
        // sweep that frees nothing is looking at a hot set, a parked set, or
        // directories it cannot park (removed, or no path to come back by).
        let (mut skip_unheld, mut skip_used, mut skip_unparkable) = (0usize, 0usize, 0usize);

        while examined < SWEEP_STEPS && parked_total < SWEEP_TAKE {
            if self.census.descriptors() <= target {
                break;
            }
            let index = self.sweep.fetch_add(1, Ordering::Relaxed) % SHARDS;
            let batch: Vec<u64> = {
                let mut hand = self.hands[index].lock().expect("reclaim hand poisoned");
                let take = SWEEP_BATCH.min(hand.len());
                hand.drain(..take).collect()
            };
            if batch.is_empty() {
                examined += SWEEP_BATCH;
                continue;
            }
            for id in batch {
                examined += 1;
                let inode = self.by_id[index]
                    .lock()
                    .expect("inode table poisoned")
                    .get(&id)
                    .cloned();
                // Gone: the guest forgot it, and the hand cleans itself up by
                // simply not putting it back.
                let Some(inode) = inode else { continue };
                self.hands[index]
                    .lock()
                    .expect("reclaim hand poisoned")
                    .push_back(id);
                if !inode.held.load(Ordering::Relaxed) {
                    skip_unheld += 1;
                    // Parked but touched since the hand last came round: hot,
                    // and resident is where hot belongs. Promotion spends the
                    // room the parks on this pass have made (plus any slack
                    // under the budget), so the census never grows past the
                    // budget by rotation — the sets swap.
                    if inode.used.swap(false, Ordering::Relaxed) {
                        // Into headroom only — never into the room this
                        // same sweep is making by parking. A working set
                        // well past the budget made every pass park a
                        // batch of cold files and revive a batch of warm
                        // ones to fill their places, each revival an open
                        // the workload had not asked for: three of five
                        // sampled revivals on a stock Mac came from here.
                        // A warm parked file is not revived at all: every
                        // operation reaches it through its parent and its
                        // name, and a descriptor of its own serves nothing.
                        // A directory is what those names are reached
                        // through, and resident it saves the walk from its
                        // nearest resident ancestor, and the check that the
                        // walk arrived, on every operation inside it.
                        let room = self.budget().saturating_sub(self.census.descriptors());
                        if inode.is_dir && promoted_total < room && inode.promote() {
                            promoted_total += 1;
                        }
                    }
                    continue;
                }
                // `swap` is the ageing: an inode used since the hand last came
                // round survives this pass and is a candidate on the next.
                if inode.used.swap(false, Ordering::Relaxed) {
                    skip_used += 1;
                    continue;
                }
                // Parked outside the shard lock: parking stats and closes a
                // descriptor, and holding the lock across those would stall
                // every worker whose path runs through that shard.
                if inode.park() {
                    parked_total += 1;
                } else {
                    skip_unparkable += 1;
                }
            }
        }

        // The pass above defers to recency, which is right up to the moment it
        // stops working: a working set hotter than the budget re-sets every
        // reference bit faster than the hand comes round, so the polite pass
        // parks nothing while the count ratchets up — a thousand a second, on
        // a machine where it was watched — until it meets the kernel's ceiling
        // and the guest sees EMFILE. Past the slack, recency is a luxury: one
        // thread keeps the hand turning and parks whatever is held, reference
        // bit or no, until the count is back under target or it has been all
        // the way around. The others skip past and go back to work.
        if self.census.descriptors() > self.budget() + slack
            && self
                .forcing
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            let mut remaining = self.census.inodes();
            while remaining > 0 && self.census.descriptors() > target {
                let index = self.sweep.fetch_add(1, Ordering::Relaxed) % SHARDS;
                let batch: Vec<u64> = {
                    let mut hand = self.hands[index].lock().expect("reclaim hand poisoned");
                    let take = SWEEP_BATCH.min(hand.len());
                    hand.drain(..take).collect()
                };
                remaining = remaining.saturating_sub(SWEEP_BATCH.max(batch.len()));
                for id in batch {
                    let inode = self.by_id[index]
                        .lock()
                        .expect("inode table poisoned")
                        .get(&id)
                        .cloned();
                    let Some(inode) = inode else { continue };
                    self.hands[index]
                        .lock()
                        .expect("reclaim hand poisoned")
                        .push_back(id);
                    if !inode.held.load(Ordering::Relaxed) {
                        continue;
                    }
                    if inode.park() {
                        parked_total += 1;
                    }
                }
            }
            self.forcing.store(false, Ordering::Release);
        }

        let open = self.census.descriptors();
        if open > self.budget() {
            self.quiet_until
                .store(open.saturating_add(slack), Ordering::Relaxed);
        }
        // At the pool's budget with most of it held by other shares: this
        // share has swept what it can, and parks what it opens the moment it
        // is bound, so the rest is theirs to let go.
        if open >= self.budget() && self.census.held.load(Ordering::Relaxed) * 2 < open {
            self.pool.reclaim_others(self);
        }
        // Sitting at the budget with nothing to park is the reclaim working,
        // not failing: everything it can reach is in use. Drifting past the
        // slack is the other thing, and the next event after it is `EMFILE`
        // inside the guest on a file that is plainly there — which is a
        // miserable thing to diagnose from that end, so it is said here.
        if open > self.budget() + slack && self.should_report() {
            tracing::warn!(
                open,
                budget = self.budget(),
                inodes = self.inode_count(),
                live = self.census.inodes(),
                examined,
                parked = parked_total,
                unheld = skip_unheld,
                used = skip_used,
                unparkable = skip_unparkable,
                "the share is holding more descriptors than it may"
            );
        }
    }

    /// Whether enough time has passed to say this again.
    ///
    /// Throttled because the thing being reported is a condition, not an
    /// event: a share that is over budget is over budget on every insert, and
    /// twenty-two thousand identical lines is both useless and, at the rate
    /// inserts arrive, a measurable cost of its own.
    fn should_report(&self) -> bool {
        const EVERY: std::time::Duration = std::time::Duration::from_secs(1);
        let mut last = self.reported.lock().expect("report clock poisoned");
        if last.elapsed() < EVERY {
            return false;
        }
        *last = std::time::Instant::now();
        true
    }

    /// How many metadata descriptors are open, and the ceiling. Diagnostics
    /// only.
    /// Whether a new descriptor would be over the budget — and so parked
    /// the moment it was bound.
    pub fn at_budget(&self) -> bool {
        self.budget() > 0 && self.census.descriptors() >= self.budget()
    }

    pub fn descriptor_usage(&self) -> (usize, usize) {
        (self.census.descriptors(), self.budget())
    }

    /// The pool this share counts into.
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// How many parked inodes this share's pool has revived because a
    /// request needed one ([`Pool::revived_on_demand`]).
    pub fn revived_on_demand(&self) -> u64 {
        self.census.reopens.load(Ordering::Relaxed) - self.census.promotions.load(Ordering::Relaxed)
    }

    /// Of [`Registry::revived_on_demand`], the directories.
    pub fn dirs_revived_on_demand(&self) -> u64 {
        self.census.dir_reopens.load(Ordering::Relaxed)
            - self.census.promotions.load(Ordering::Relaxed)
    }

    /// How many inodes are live. Diagnostics only.
    pub fn inode_count(&self) -> usize {
        self.by_id
            .iter()
            .map(|shard| shard.lock().expect("inode table poisoned").len())
            .sum()
    }
}

/// How many entries one sweep of a shard reads, and how many of them it may
/// park.
///
/// The scan bound keeps the cost of a sweep flat as a share grows; the take
/// bound keeps one sweep from closing thousands of descriptors that are about
/// to be wanted again. Neither has to be exactly right, because a sweep that
/// did not free enough is followed by another once the count has grown.
///
/// The step bound is what makes the reclaim cost independent of how big the
/// share has become. Walking the inode table instead does not: a sweep of a
/// three-hundred-thousand-inode table, repeated on every insert that finds
/// itself over budget, is billions of loads — measured, it turned a
/// ten-second tree copy into eight minutes.
const SWEEP_STEPS: usize = 8192;
const SWEEP_TAKE: usize = 1024;
/// How many ids are taken from one shard's hand before moving to the next.
const SWEEP_BATCH: usize = 256;

/// How far above the budget a share may drift before every insert sweeps
/// again, as a fraction of the budget.
///
/// Both bounds matter. Without hysteresis, a share whose whole working set is
/// hot sweeps every shard on every insert to be told the same thing, which is
/// what turned a twelve-second install into a four-minute one. Without a hard
/// limit on the drift, hysteresis is just the original unbounded growth with
/// extra steps, and the process still meets the kernel's ceiling. So the drift
/// is capped well inside the reserve the budget already leaves.
const SWEEP_SLACK_DIVISOR: usize = 64;

/// How often an over-budget share is swept while it is still under the red
/// line.
const SWEEP_EVERY_MS: usize = 100;

/// How far past the budget the count may breathe before sweeps stop being
/// paced. Bounded by both scales: a slice of the ceiling so the process's
/// other descriptors keep their room at the worst moment between sweeps, and
/// a slice of the budget so a deliberately tiny test budget still meets its
/// red line instead of hiding under a machine-sized one.
fn descriptor_red_headroom() -> usize {
    let ceiling = crate::sys::descriptor_ceiling() as usize;
    (ceiling / 32).min(descriptor_budget() / 4).max(64)
}

/// The fewest descriptors a share's budget is ever lowered to, by a relief
/// for a full file table ([`Registry::relieve_system`]). Low enough that the
/// share stops taking the table, and high enough that a share which has been
/// relieved does not thrash on every open.
const LOWEST_BUDGET: usize = 1024;

/// How many metadata descriptors one share may hold open.
///
/// The guest decides how many inodes it remembers, and it is under no
/// obligation to remember few: nothing pressures a dentry cache in an idle
/// eight-gigabyte VM, so FORGET may never come for a tree the container walked
/// once. Left unbounded, one descriptor per remembered inode meets
/// `kern.maxfilesperproc` — which it does, three copies into a
/// sixty-six-thousand-file package tree, and the guest sees `EMFILE` from
/// `open` on a file that is plainly there.
///
/// So the descriptor is treated as what it is: a cache of where the file lives,
/// not the file's identity. Identity is `(dev, ino)`, and a parked inode
/// reopens by path and re-checks it.
///
/// Three quarters of the ceiling, less a reserve for everything else the
/// process opens — the guest's open files, its directories, the VMM's disks,
/// its sockets, the network sidecar's.
///
/// Generous on purpose. Parking is not free: a parked inode is reopened by
/// path on next use, which is an `open` the workload did not ask for, and if
/// the name has moved in between it is an ESTALE the workload has to recover
/// from. So the budget is a ceiling to stay under, not a size to run at, and
/// it is set high enough that an ordinary package tree never reaches it.
///
/// Halving it, briefly, proved the point: a sixty-six-thousand-file install
/// wants about ninety thousand inodes, and against a ninety-two-thousand
/// budget it thrashed — park, revive, park — turning a twelve-second install
/// into a four-minute one.
fn descriptor_budget() -> usize {
    // Overridable so the reclaim can be exercised against a few thousand
    // inodes instead of a hundred thousand, which is the difference between a
    // test that runs in a second and one nobody runs.
    if let Some(budget) = std::env::var("LIGHTER_FS_FD_BUDGET")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        return budget.max(8);
    }
    // The reserve is proportional with a floor, not flat. A flat 8192 was
    // sized on a machine whose ceiling was 184,320 and left a stock Mac —
    // `kern.maxfilesperproc` of 10,240 — a budget of 1,536, which a pnpm
    // install walks straight through. A fifth of the ceiling covers the
    // guest's open files, the VMM's disks and sockets, and the sidecar on
    // either machine.
    let ceiling = crate::sys::descriptor_ceiling();
    let reserve = (ceiling / 8).max(2048);
    let own = (ceiling.saturating_sub(reserve) / 4) * 3;
    // A fifth of the Mac's file table at most. The process's ceiling is a
    // third to a half of the table, and every program on the Mac opens from
    // the table, so three quarters of the ceiling let a cache take a third
    // of the machine's files (#95: 160,000 of 491,520, the table then filled
    // by another program, and the user logged out). On a stock Mac the
    // ceiling is the smaller bound and nothing changes: 6,144 either way.
    let table = crate::sys::file_table().map_or(u64::MAX, |(_, most)| most / 5);
    own.min(table).max(1024) as usize
}

/// `prefix/name`, or `name` alone under a resident directory.
pub fn join(prefix: &Option<std::ffi::CString>, name: &std::ffi::CStr) -> std::ffi::CString {
    match prefix {
        None => name.to_owned(),
        Some(prefix) => {
            let mut joined = prefix.as_bytes().to_vec();
            joined.push(b'/');
            joined.extend_from_slice(name.to_bytes());
            std::ffi::CString::new(joined).expect("no interior NUL in a joined path")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::os::unix::fs::MetadataExt;

    /// A temporary directory that cleans itself up.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let path = std::env::temp_dir().join(format!(
                "lighter-inode-{name}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Scratch(path)
        }

        fn registry(&self) -> Registry {
            let fd = crate::sys::open_root(&self.0).unwrap();
            let st = crate::sys::stat_fd(fd.as_raw_fd()).unwrap();
            Registry::new(fd, st.st_dev as i64, st.st_ino)
        }

        fn registry_in(&self, pool: &Pool) -> Registry {
            let fd = crate::sys::open_root(&self.0).unwrap();
            let st = crate::sys::stat_fd(fd.as_raw_fd()).unwrap();
            Registry::in_pool(fd, st.st_dev as i64, st.st_ino, pool)
        }

        /// A real file, and the numbers the filesystem gave it.
        ///
        /// Real rather than fabricated because the registry now verifies that a
        /// descriptor still answers to the numbers it was filed under — which
        /// is the whole point of it, and which invented numbers cannot satisfy.
        fn file(&self, name: &str) -> (OwnedFd, i64, u64) {
            let path = self.0.join(name);
            std::fs::write(&path, name.as_bytes()).unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            let fd = crate::sys::open_path(&path, 0, 0).unwrap();
            (fd, meta.dev() as i64, meta.ino())
        }

        /// A real directory, and the numbers the filesystem gave it.
        fn dir(&self, name: &str) -> (OwnedFd, i64, u64) {
            let path = self.0.join(name);
            std::fs::create_dir(&path).unwrap();
            let meta = std::fs::metadata(&path).unwrap();
            let fd = crate::sys::open_path(&path, 0, 0).unwrap();
            (fd, meta.dev() as i64, meta.ino())
        }

        fn link(&self, from: &str, to: &str) -> OwnedFd {
            std::fs::hard_link(self.0.join(from), self.0.join(to)).unwrap();
            crate::sys::open_path(&self.0.join(to), 0, 0).unwrap()
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Two names for one file must be one inode, or the guest sees two
    /// different `nodeid`s for something `stat` says is the same file — and
    /// `find -samefile` and every build system's hard-link cache disagree with
    /// the kernel.
    #[test]
    fn one_host_file_is_one_nodeid_however_many_names() {
        let scratch = Scratch::new("names");
        let reg = scratch.registry();
        let (fd, dev, ino) = scratch.file("original");
        let first = reg.insert(fd, dev, ino, false, false, None);
        let second = reg.insert(
            scratch.link("original", "alias"),
            dev,
            ino,
            false,
            false,
            None,
        );
        assert_eq!(first, second);
        assert_eq!(reg.inode_count(), 2, "root plus the one file");
    }

    /// Two lookups mean two forgets. Dropping on the first would hand the guest
    /// a dangling nodeid it is still entitled to use.
    #[test]
    fn an_inode_survives_until_every_lookup_is_forgotten() {
        let scratch = Scratch::new("forget");
        let reg = scratch.registry();
        let (fd, dev, ino) = scratch.file("counted");
        let id = reg.insert(fd, dev, ino, false, false, None);
        assert_eq!(reg.relookup(dev, ino, None), Some(id), "a second lookup");

        reg.forget(id, 1);
        assert!(reg.get(id).is_some(), "one forget of two must not drop it");
        reg.forget(id, 1);
        assert!(reg.get(id).is_none());
        assert_eq!(reg.inode_count(), 1, "only the root remains");
    }

    /// The kernel may batch forgets, and it may over-count after an abort.
    #[test]
    fn a_batched_or_excessive_forget_does_not_underflow() {
        let scratch = Scratch::new("batch");
        let reg = scratch.registry();
        let (fd, dev, ino) = scratch.file("counted");
        let id = reg.insert(fd, dev, ino, false, false, None);
        reg.forget(id, u64::MAX);
        assert!(reg.get(id).is_none());
        reg.forget(id, 1);
    }

    /// The root has no FORGET in the protocol, and a guest that sent one must
    /// not be able to unmount itself.
    #[test]
    fn the_root_cannot_be_forgotten() {
        let scratch = Scratch::new("root");
        let reg = scratch.registry();
        reg.forget(ROOT_ID, u64::MAX);
        assert!(reg.get(ROOT_ID).is_some());
    }

    /// A forgotten identity must be re-lookupable, with a fresh nodeid rather
    /// than the old one: the guest may still have the old number in flight.
    #[test]
    fn a_reinserted_file_gets_a_new_nodeid() {
        let scratch = Scratch::new("reinsert");
        let reg = scratch.registry();
        let (fd, dev, ino) = scratch.file("here");
        let first = reg.insert(fd, dev, ino, false, false, None);
        reg.forget(first, 1);
        let second = reg.insert(
            crate::sys::open_path(&scratch.path().join("here"), 0, 0).unwrap(),
            dev,
            ino,
            false,
            false,
            None,
        );
        assert_ne!(first, second);
    }

    /// The inode-reuse bug, reproduced at the layer it lives in.
    ///
    /// A real file is registered, then deleted while its descriptor is still
    /// held — exactly what a package install does to its temporaries. A second,
    /// unrelated file then arrives claiming the same numbers, which APFS
    /// genuinely does hand out again. It must not be given the first file's
    /// nodeid, because the guest would then treat two files as one.
    #[test]
    fn numbers_that_name_a_place_are_told_apart_by_birth() {
        // An SMB share without file ids numbers a file by its name, and a
        // descriptor on a file that was replaced still answers to the numbers:
        // here the first file stays where it is, which is how such a share
        // looks to `still_is`, and only the birth time differs.
        let scratch = Scratch::new("by-birth");
        let reg = scratch.registry();
        let (held, dev, ino) = scratch.file("pg_internal.init");
        let first_born = Some((1_000, 0));
        let replacement_born = Some((2_000, 0));

        let local = reg.insert(held, dev, ino, false, false, first_born);
        assert_eq!(
            reg.relookup(dev, ino, replacement_born),
            Some(local),
            "where numbers identify a file, a birth time is not asked"
        );

        // A share learned as one whose numbers name a place.
        let fresh = Scratch::new("by-birth-net");
        let reg = fresh.registry();
        reg.identify_by_birth(dev, true);
        let (held, dev, ino) = fresh.file("pg_internal.init");
        let first = reg.insert(held, dev, ino, false, false, first_born);
        assert_eq!(
            reg.relookup(dev, ino, first_born),
            Some(first),
            "the same file, born when it was"
        );
        assert!(
            reg.relookup(dev, ino, replacement_born).is_none(),
            "another file at the same numbers is not this one"
        );
        // The numbers again, as the share gives its replacement.
        let successor = fresh.link("pg_internal.init", "successor");
        let second = reg.insert(successor, dev, ino, false, false, replacement_born);
        assert_ne!(first, second, "the replacement is an inode of its own");
        assert!(
            reg.identified(dev, ino, replacement_born)
                .is_some_and(|inode| inode.id() == second),
            "and is what the numbers name now"
        );
        assert!(
            reg.get(first).is_some(),
            "the first is kept for whoever holds it"
        );
    }

    #[test]
    fn a_reused_inode_number_does_not_alias_onto_the_dead_file() {
        let scratch = Scratch::new("reuse");
        let reg = scratch.registry();

        let (held, dev, ino) = scratch.file("doomed");
        let first = reg.insert(held, dev, ino, false, false, None);

        // The name goes; our descriptor, and the guest's nodeid, remain.
        std::fs::remove_file(scratch.path().join("doomed")).unwrap();
        assert!(
            reg.get(first).is_some(),
            "an unlinked open file must survive"
        );

        // A different file, which the filesystem has handed the same numbers.
        let (fresh, _, _) = scratch.file("successor");

        assert!(
            reg.relookup(dev, ino, None).is_none(),
            "the dead file must stop answering to its old numbers"
        );
        let second = reg.insert(fresh, dev, ino, false, false, None);
        assert_ne!(
            first, second,
            "two different files were given the same nodeid"
        );
    }

    /// Parking is a descriptor decision, not an identity one: the inode keeps
    /// answering to the same nodeid and the same numbers, and the next use
    /// reopens it.
    #[test]
    fn a_name_promised_away_twice_stays_gone_until_both_apply() {
        // An unlink, a create of the name and an unlink again, all queued:
        // the first unlink applying must not take the second's promise.
        let scratch = Scratch::new("gone-twice");
        let reg = scratch.registry();
        let (fd, dev, ino) = scratch.dir("d");
        let dir = reg
            .get(reg.insert(fd, dev, ino, true, false, None))
            .unwrap();
        dir.add_pending_gone(b"f");
        dir.add_pending_gone(b"f");
        dir.remove_pending_gone(b"f");
        assert!(
            dir.name_pending_gone(b"f"),
            "the second promise went with the first"
        );
        dir.remove_pending_gone(b"f");
        assert!(!dir.name_pending_gone(b"f"));
        assert!(!dir.has_promises());
    }

    #[test]
    fn a_file_holds_no_descriptor() {
        // A file is reached by its parent and name, or its identity, each
        // time it is needed; only a directory, which every name inside it is
        // reached through, keeps one.
        let scratch = Scratch::new("file-unheld");
        let reg = scratch.registry();
        let root_held = reg.descriptor_usage().0;
        let (fd, dev, ino) = scratch.file("plain");
        let id = reg.insert(fd, dev, ino, false, false, None);
        assert_eq!(reg.descriptor_usage().0, root_held);
        let inode = reg.get(id).unwrap();
        let reference = inode.reference().expect("a file reopens when needed");
        let st = crate::sys::stat_fd(reference.raw_fd()).unwrap();
        assert_eq!((st.st_dev as i64, st.st_ino), (dev, ino));
        drop(reference);
        assert_eq!(reg.descriptor_usage().0, root_held);
    }

    #[test]
    fn a_parked_inode_comes_back() {
        let scratch = Scratch::new("park-revive");
        let reg = scratch.registry();
        let (fd, dev, ino) = scratch.dir("parked");
        let id = reg.insert(fd, dev, ino, true, false, None);
        let inode = reg.get(id).unwrap();

        assert!(inode.park(), "a directory must be parkable");
        assert!(
            inode.fd.read().unwrap().is_none(),
            "parking must actually let the descriptor go"
        );

        let reference = inode.reference().expect("a parked inode must reopen");
        let st = crate::sys::stat_fd(reference.raw_fd()).unwrap();
        assert_eq!((st.st_dev as i64, st.st_ino), (dev, ino));
    }

    /// The path a descriptor was parked at is a hint, not a promise. If it now
    /// names a different file the guest must be told its nodeid is stale
    /// rather than handed the wrong file — which is the same failure APFS
    /// inode reuse produces, arriving by a different route.
    #[test]
    fn a_parked_inode_whose_name_was_taken_is_stale() {
        let scratch = Scratch::new("park-stolen");
        let reg = scratch.registry();
        let (fd, dev, ino) = scratch.dir("victim");
        let id = reg.insert(fd, dev, ino, true, false, None);
        let inode = reg.get(id).unwrap();
        assert!(inode.park());

        let path = scratch.0.join("victim");
        std::fs::remove_dir(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        assert_eq!(
            inode.reference().err(),
            Some(crate::errno::linux::ESTALE),
            "a reopen that lands on another directory must not be handed out"
        );
    }

    /// An unlinked file has no path to be reopened by, and its descriptor is
    /// the only thing keeping the guest's open handle working. Parking it
    /// would lose the file.
    /// A parked inode revives across a rename.
    ///
    /// The remembered path is stale the moment anything moves the file, and
    /// answering ESTALE for a file that plainly exists — merely elsewhere —
    /// punishes the guest for the host's tidying. `/.vol` opens the inode by
    /// identity, and the birth time check keeps a recycled inode number from
    /// impersonating it.
    #[test]
    fn a_parked_inode_survives_being_renamed() {
        let scratch = Scratch::new("volfs");
        let reg = scratch.registry();
        let (fd, dev, ino) = scratch.dir("original");
        let id = reg.insert(fd, dev, ino, true, false, None);
        let inode = reg.get(id).unwrap();
        assert!(inode.park());
        std::fs::rename(scratch.0.join("original"), scratch.0.join("moved")).unwrap();
        let reference = inode
            .reference()
            .expect("a renamed directory is still the same directory");
        let st = crate::sys::stat_fd(reference.raw_fd()).unwrap();
        assert_eq!(
            st.st_ino, ino,
            "the revived descriptor must be the same inode"
        );
    }

    /// A parked inode whose file is gone answers ESTALE, not somebody else.
    #[test]
    fn a_parked_inode_does_not_survive_deletion() {
        let scratch = Scratch::new("volfs-gone");
        let reg = scratch.registry();
        let (fd, dev, ino) = scratch.dir("doomed");
        let id = reg.insert(fd, dev, ino, true, false, None);
        let inode = reg.get(id).unwrap();
        assert!(inode.park());
        std::fs::remove_dir(scratch.0.join("doomed")).unwrap();
        assert!(
            inode.reference().is_err(),
            "a deleted directory must not revive as anything"
        );
    }

    /// The tally is the only thing standing between a share and the kernel's
    /// descriptor ceiling, so it has to survive the full cycle. It did not:
    /// parking decremented it and reviving did not increment it, so on a
    /// workload that parks and revives — which is every workload big enough to
    /// park at all — it drifted down, stopped triggering a reclaim, and the
    /// process climbed to exactly `kern.maxfilesperproc` while the counter
    /// insisted it was well under budget.
    #[test]
    fn the_descriptor_tally_survives_park_and_revive() {
        let scratch = Scratch::new("tally");
        let reg = scratch.registry();
        let root_held = reg.descriptor_usage().0;

        let (fd, dev, ino) = scratch.dir("counted");
        let id = reg.insert(fd, dev, ino, true, false, None);
        assert_eq!(reg.descriptor_usage().0, root_held + 1);

        let inode = reg.get(id).unwrap();
        assert!(inode.park());
        assert_eq!(
            reg.descriptor_usage().0,
            root_held,
            "parking must be counted"
        );

        inode.reference().expect("a parked inode must reopen");
        assert_eq!(
            reg.descriptor_usage().0,
            root_held + 1,
            "reviving must be counted too, or the tally drifts down forever"
        );

        drop(inode);
        reg.forget(id, 1);
        assert_eq!(
            reg.descriptor_usage().0,
            root_held,
            "a forgotten inode must give its descriptor back"
        );
    }

    /// The reclaim has to actually reclaim. It did not: parked at exactly the
    /// budget, finding nothing to park, and re-sweeping every shard on every
    /// insert — which turned a twelve-second package install into a
    /// four-minute one and logged a hundred thousand warnings doing it.
    ///
    /// This is the shape of that failure, at a thousandth of the size.
    #[test]
    fn the_reclaim_keeps_a_share_under_its_budget() {
        // SAFETY: single-threaded test setup, before any registry is built.
        unsafe { std::env::set_var("LIGHTER_FS_FD_BUDGET", "256") };
        let scratch = Scratch::new("budget");
        let reg = scratch.registry();
        assert_eq!(reg.descriptor_usage().1, 256);

        for n in 0..2000 {
            let (fd, dev, ino) = scratch.file(&format!("f{n}"));
            reg.insert(fd, dev, ino, false, false, None);
        }

        let (open, budget) = reg.descriptor_usage();
        unsafe { std::env::remove_var("LIGHTER_FS_FD_BUDGET") };
        assert!(
            open <= budget + budget / 4,
            "held {open} descriptors against a budget of {budget}"
        );
    }

    /// A share bigger than one sweep can carry must still be kept under its
    /// budget.
    ///
    /// Sized deliberately: the failure this catches only appears once a shard
    /// holds more inodes than one sweep may take from it. Below that every
    /// candidate fits in the batch and the reclaim looks fine. Above it the
    /// batch filled with inodes that were *already* parked — permanently cold,
    /// so chosen first every time, and refused by `park()` for having nothing
    /// to park — and the sweep freed almost nothing while reporting sixteen
    /// thousand candidates considered. Measured on a package install, 16,384
    /// chosen and 27 parked.
    #[test]
    fn a_share_larger_than_one_sweep_is_still_kept_in_budget() {
        // SAFETY: single-threaded test setup, before any registry is built.
        unsafe { std::env::set_var("LIGHTER_FS_FD_BUDGET", "4096") };
        let scratch = Scratch::new("big");
        let reg = scratch.registry();

        // Big enough that most of the table is parked and the parked ones
        // dominate every shard's iteration order. That is the shape that
        // broke: the sweep spent its whole budget skipping inodes it had
        // already parked, found one that still held a descriptor, and let the
        // share drift sixteen thousand descriptors over the budget.
        const FILES: usize = 24_000;
        for n in 0..FILES {
            let (fd, dev, ino) = scratch.file(&format!("b{n}"));
            reg.insert(fd, dev, ino, false, false, None);
        }

        let (open, budget) = reg.descriptor_usage();
        unsafe { std::env::remove_var("LIGHTER_FS_FD_BUDGET") };
        assert!(
            open <= budget * 2,
            "held {open} descriptors against a budget of {budget} over {FILES} inodes"
        );
    }

    /// A working set hotter than the budget must still be held near it.
    ///
    /// The shape that produced EMFILE on a stock Mac (`kern.maxfilesperproc`
    /// of 10,240): every inode is touched again before the hand comes back
    /// around, so the recency pass clears reference bits and parks nothing,
    /// every pass, while the count climbs about a thousand a second until it
    /// meets the kernel's ceiling. Past the slack the reclaim has to stop
    /// deferring to recency and park hot inodes anyway.
    #[test]
    fn a_working_set_hotter_than_the_budget_is_still_bounded() {
        // SAFETY: single-threaded test setup, before any registry is built.
        unsafe { std::env::set_var("LIGHTER_FS_FD_BUDGET", "256") };
        let scratch = Scratch::new("hot");
        let reg = scratch.registry();
        let mut ids = Vec::new();
        let mut worst = 0usize;
        for n in 0..1200 {
            let (fd, dev, ino) = scratch.file(&format!("h{n}"));
            ids.push(reg.insert(fd, dev, ino, false, false, None));
            // Everything stays hot — and parked inodes are revived, the way
            // an install re-walks the tree it is writing.
            if n % 64 == 0 {
                for &id in &ids {
                    if let Some(inode) = reg.get(id) {
                        let _ = inode.reference();
                    }
                }
                // Every real op runs the same check through dispatch; the
                // revival loop above stands in for a burst of them.
                reg.reclaim_if_over_budget();
            }
            worst = worst.max(reg.descriptor_usage().0);
        }
        let budget = reg.descriptor_usage().1;
        unsafe { std::env::remove_var("LIGHTER_FS_FD_BUDGET") };
        // Revival between sweeps means the count breathes above the budget;
        // what it must never do is ratchet toward the ceiling.
        assert!(
            worst <= budget * 3,
            "descriptors reached {worst} against a budget of {budget} with everything hot"
        );
    }

    /// A share as a pool asks it for relief: its registry, enrolled.
    struct Share(Arc<Registry>);

    impl Release for Share {
        fn release_device(&self, dev: i64) -> usize {
            self.0.release_device(dev, |_| {})
        }

        fn relieve_device(&self, _dev: i64) -> usize {
            0
        }

        fn relieve_system(&self) -> usize {
            self.0.relieve_system(|_| {})
        }

        fn reclaim_unless(&self, asking: &Registry) {
            if !std::ptr::eq(Arc::as_ptr(&self.0), asking) {
                self.0.reclaim_if_over_budget();
            }
        }
    }

    /// A share enrolled in `pool`, over a scratch directory of its own.
    fn enrolled(scratch: &Scratch, pool: &Pool, budget: usize) -> Arc<Share> {
        let share = Arc::new(Share(Arc::new(scratch.registry_in(pool))));
        pool.enroll(Arc::downgrade(&share) as Weak<dyn Release>);
        share.0.census.budget.store(budget, Ordering::Relaxed);
        share
    }

    /// A lowered budget is a loan: once the window has passed with the Mac's
    /// table no more than three quarters full, as it is on a machine running
    /// tests, it doubles back a step at a time, to where it was.
    #[test]
    fn a_lowered_budget_is_raised_again_once_the_table_has_room() {
        let scratch = Scratch::new("system-recover");
        let pool = Pool::default();
        let share = enrolled(&scratch, &pool, 4096);
        let enfile = crate::errno::linux::ENFILE;
        pool.relieve_system(enfile);
        *pool.relieved.lock().unwrap() =
            Some(std::time::Instant::now() - crate::remote::RELIEF_EVERY);
        pool.relieve_system(enfile);
        assert_eq!(share.0.descriptor_usage().1, 1024);

        // Inside the window, nothing moves.
        assert_eq!(share.0.descriptor_usage().1, 1024);
        let window_passed = || {
            *pool.squeeze.moved.lock().unwrap() = Some(std::time::Instant::now() - RECOVER_EVERY);
        };
        window_passed();
        assert_eq!(share.0.descriptor_usage().1, 2048, "not raised a step");
        window_passed();
        assert_eq!(share.0.descriptor_usage().1, 4096, "not raised back");
        window_passed();
        assert_eq!(
            share.0.descriptor_usage().1,
            4096,
            "raised past where it was"
        );
    }

    /// The budget is the pool's and each share sweeps only its own, so a
    /// share that filled the budget and went quiet used to keep it, while a
    /// busy share beside it parked everything it opened. The busy share now
    /// has the quiet one sweep.
    #[test]
    fn a_quiet_share_holding_the_pools_budget_is_swept_by_a_busy_one() {
        let quiet_dir = Scratch::new("pool-quiet");
        let busy_dir = Scratch::new("pool-busy");
        let pool = Pool::default();
        let quiet = enrolled(&quiet_dir, &pool, 256);
        let busy = enrolled(&busy_dir, &pool, 256);
        for n in 0..256 {
            let (fd, dev, ino) = quiet_dir.dir(&format!("q{n}"));
            quiet.0.insert(fd, dev, ino, true, false, None);
        }
        let held_quiet = quiet.0.census.held.load(Ordering::Relaxed);
        assert!(held_quiet >= 250, "the quiet share held only {held_quiet}");
        for n in 0..64 {
            let (fd, dev, ino) = busy_dir.dir(&format!("b{n}"));
            busy.0.insert(fd, dev, ino, true, false, None);
        }
        assert!(
            busy.0.census.held.load(Ordering::Relaxed) < 8,
            "the busy share held its directories with the pool at its budget"
        );

        // The busy share's requests sweep, paced, as they would.
        for _ in 0..12 {
            std::thread::sleep(std::time::Duration::from_millis(SWEEP_EVERY_MS as u64 + 10));
            busy.0.reclaim_if_over_budget();
        }

        let held_quiet_after = quiet.0.census.held.load(Ordering::Relaxed);
        assert!(
            held_quiet_after <= 224,
            "the quiet share still holds {held_quiet_after} of the pool's 256"
        );
        assert!(pool.descriptors() <= 256);
    }

    /// `ENFILE` is the Mac's table on its own disks. On a network volume it
    /// may be the server's, and is the table's only when the table is nearly
    /// full, which it is not on a machine running tests.
    #[test]
    fn enfile_is_the_macs_table_on_its_own_disks_and_the_servers_otherwise() {
        use crate::errno::linux::{EAGAIN, EMFILE, ENFILE, ENOENT};
        assert_eq!(Shortage::of(ENFILE, None), Some(Shortage::Table));
        assert_eq!(Shortage::of(EMFILE, None), None, "EMFILE is the process's");
        assert_eq!(Shortage::of(ENOENT, None), None);
        assert_eq!(Shortage::of(EAGAIN, Some(7)), Some(Shortage::Volume(7)));
        assert_eq!(Shortage::of(EMFILE, Some(7)), Some(Shortage::Volume(7)));
        assert_eq!(Shortage::of(ENFILE, Some(7)), Some(Shortage::Volume(7)));
        assert_eq!(Shortage::of(ENOENT, Some(7)), None);
    }

    /// A full file table is the whole machine's, so every share in the pool
    /// lets go of what it holds, and holds a lower budget from then on.
    #[test]
    fn a_full_file_table_halves_the_budget_and_parks_what_is_held() {
        let scratch = Scratch::new("system-full");
        let pool = Pool::default();
        let share = Arc::new(Share(Arc::new(scratch.registry_in(&pool))));
        pool.enroll(Arc::downgrade(&share) as Weak<dyn Release>);
        let reg = share.0.clone();
        reg.census.budget.store(4096, Ordering::Relaxed);
        for n in 0..300 {
            let (fd, dev, ino) = scratch.dir(&format!("s{n}"));
            reg.insert(fd, dev, ino, true, false, None);
        }
        assert!(reg.descriptor_usage().0 >= 300);

        let closed = pool.relieve_system(crate::errno::linux::ENFILE);

        let (open, budget) = reg.descriptor_usage();
        assert_eq!(budget, 2048);
        assert!(closed >= 300, "closed only {closed}");
        assert!(open < 300, "still holding {open} descriptors");
        assert_eq!(pool.descriptors(), open);
    }

    /// Workers refused by one shortage are one event: the first lets go and
    /// halves the budget, the rest inside the window do not halve it again.
    /// Once the window has passed, the next shortage halves it again, and it
    /// stops at the floor.
    #[test]
    fn a_relief_inside_its_window_is_not_repeated_and_the_floor_holds() {
        let scratch = Scratch::new("system-window");
        let pool = Pool::default();
        let share = Arc::new(Share(Arc::new(scratch.registry_in(&pool))));
        pool.enroll(Arc::downgrade(&share) as Weak<dyn Release>);
        let reg = share.0.clone();
        reg.census.budget.store(4096, Ordering::Relaxed);
        let enfile = crate::errno::linux::ENFILE;

        pool.relieve_system(enfile);
        assert_eq!(reg.descriptor_usage().1, 2048);
        assert_eq!(pool.relieve_system(enfile), 0, "inside the window");
        assert_eq!(reg.descriptor_usage().1, 2048);

        // As if a second had passed since the last relief.
        let window_passed = || {
            *pool.relieved.lock().unwrap() =
                Some(std::time::Instant::now() - crate::remote::RELIEF_EVERY);
        };
        window_passed();
        pool.relieve_system(enfile);
        assert_eq!(reg.descriptor_usage().1, 1024);
        window_passed();
        pool.relieve_system(enfile);
        assert_eq!(reg.descriptor_usage().1, 1024, "never below the floor");
    }

    /// A budget already under the floor is a deliberate small one (a test's,
    /// or an operator's), and a relief does not raise it.
    #[test]
    fn a_relief_never_raises_a_budget_already_under_the_floor() {
        let scratch = Scratch::new("system-small");
        let pool = Pool::default();
        let share = Arc::new(Share(Arc::new(scratch.registry_in(&pool))));
        pool.enroll(Arc::downgrade(&share) as Weak<dyn Release>);
        let reg = share.0.clone();
        reg.census.budget.store(512, Ordering::Relaxed);

        pool.relieve_system(crate::errno::linux::ENFILE);

        assert_eq!(reg.descriptor_usage().1, 512);
    }

    /// The budget has to be under what the kernel will actually allow, or it
    /// is not a budget at all — which is how a package tree three copies deep
    /// produced EMFILE inside the guest on a file that was plainly there.
    #[test]
    fn the_descriptor_budget_leaves_room() {
        let budget = descriptor_budget() as u64;
        let ceiling = crate::sys::descriptor_ceiling();
        assert!(
            budget < ceiling,
            "budget {budget} must be under the ceiling {ceiling}"
        );
        // And the Mac's table, which every program opens from (#95).
        let (_, table) = crate::sys::file_table().unwrap();
        assert!(
            budget <= (table / 5).max(1024),
            "budget {budget} takes more than a fifth of the Mac's table of {table}"
        );
    }

    #[test]
    fn a_new_file_shows_a_number_a_double_can_hold_until_the_host_has_one() {
        let scratch = Scratch::new("temporary");
        let registry = scratch.registry();
        let meta = PendingMeta {
            mode: libc::S_IFREG as u32 | 0o644,
            born: (0, 0),
            atime: (0, 0),
            mtime: (0, 0),
        };
        let (_, a) = registry.insert_pending(1, meta, PendingKind::File);
        let (id, b) = registry.insert_pending(1, meta, PendingKind::File);
        assert_ne!(a.guest_ino() as f64, b.guest_ino() as f64);
        assert_eq!(b.guest_ino() as f64 as u64, b.guest_ino());
        registry.bind_pending_parked(id, &b, 1, 4242, (1, 0));
        assert_eq!(b.guest_ino(), 4242);
    }
}
