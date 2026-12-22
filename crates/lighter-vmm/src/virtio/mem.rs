//! virtio-mem: memory the guest plugs in, not memory it is lent.
//!
//! The balloon lends pages back to the host, and it works for the pages; but
//! the guest kernel built its page array for every byte it was given at boot,
//! 1.5% of the configured RAM (190 MiB of a 12 GiB guest's 650 MB idle
//! footprint on an M5), and no amount of lending returns that. virtio-mem is
//! the other model: the guest boots with a base of RAM and a range beside it
//! that is empty, the host says how much of the range it may use
//! (`requested_size`), and the guest plugs blocks in and out to match. Linux
//! onlines a plugged block as ordinary memory and offlines an unplugged one,
//! and with `MHP_MEMMAP_ON_MEMORY` a block's page array lives inside the
//! block and leaves with it. What is not plugged costs the host nothing.
//!
//! One block is 128 MiB, the same as an arm64 Linux memory block with 4 KiB
//! pages, so the driver runs in its big-block mode with one device block per
//! Linux block and no partial blocks to reason about. The range is reserved
//! up front, and a block's host backing follows the block: plugged, it is
//! handed to a worker that backs it behind the guest's first accesses
//! (`MemState::plugs`), which back what they reach before it does; unplugged,
//! its pages and the host's bookkeeping for them go
//! (`GuestMemory::retire`), and with `VIRTIO_MEM_F_UNPLUGGED_INACCESSIBLE`
//! offered it is one the guest has promised not to touch.
//!
//! The host decides the size (`MemState::set_requested_bytes`, then the
//! transport's configuration-change interrupt); the guest only ever asks to
//! plug or unplug within it. Who decides, and from what, is the memory
//! policy's business, not this file's.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use super::mmio::{COMMON_FEATURES, VirtioMmio};
use super::queue::Virtqueue;
use super::{Serviced, VirtioDevice, device_type};
use crate::memory::GuestMemory;

/// One device block: an arm64 Linux memory block.
pub const BLOCK_SIZE: u64 = 128 << 20;

/// The guest never touches unplugged memory, so the host may release it.
const F_UNPLUGGED_INACCESSIBLE: u64 = 1 << 1;

const REQ_PLUG: u16 = 0;
const REQ_UNPLUG: u16 = 1;
const REQ_UNPLUG_ALL: u16 = 2;
const REQ_STATE: u16 = 3;

const RESP_ACK: u16 = 0;
const RESP_NACK: u16 = 1;
const RESP_ERROR: u16 = 3;

const STATE_PLUGGED: u16 = 0;
const STATE_UNPLUGGED: u16 = 1;
const STATE_MIXED: u16 = 2;

/// `struct virtio_mem_req`: type, three words of padding, then the address
/// and the block count for every request kind, and three more words.
const REQ_LEN: usize = 24;
/// `struct virtio_mem_resp`: type, three words of padding, the state.
const RESP_LEN: usize = 10;

/// What the host and the device share about the range: where it is, how
/// much of it the host has offered, how much the guest holds.
#[derive(Debug)]
pub struct MemState {
    /// RAM the guest booted with, beside the range.
    base: u64,
    addr: u64,
    region: u64,
    requested: AtomicU64,
    /// Prefix safe for guest access. Eager/background modes publish completed
    /// backing; demand mode can expose the range once first-access handlers
    /// are installed. Only this memory may be offered to Linux.
    available: AtomicU64,
    preparation_cancelled: Mutex<bool>,
    preparation_changed: Condvar,
    plugged: AtomicU64,
    /// One flag per block, set while the guest holds it. Written only by the
    /// device, which its transport's lock makes one thread at a time.
    blocks: Vec<AtomicBool>,
    /// Where newly plugged blocks are announced, by index, and `None` when
    /// the machine stops; set when something is listening (`plugs`).
    announce: OnceLock<Sender<Option<usize>>>,
    /// When the offer last went up, as the process's monotonic
    /// milliseconds, or `u64::MAX` for never; a shrink waits a while after
    /// it (`MemControl::held`). The first offer, at boot, is not a growth:
    /// a container that comes back with the machine keeps it whole by
    /// running, and a machine with none should reach its floor at once.
    grown_at: AtomicU64,
    /// When the offer last changed, in the same milliseconds.
    changed_at: AtomicU64,
    /// When the guest last plugged a block, or its driver started over, in
    /// the same milliseconds: how a growth it cannot make is told from one
    /// it is still making (`MemControl::plug_stalled`).
    plugged_at: AtomicU64,
}

impl MemState {
    /// A range of `region` bytes at guest-physical `addr`, both multiples of
    /// the block size, beside `base` bytes of RAM, with `requested` bytes
    /// offered to begin with.
    pub fn new(base: u64, addr: u64, region: u64, requested: u64) -> MemState {
        debug_assert_eq!(addr % BLOCK_SIZE, 0);
        debug_assert_eq!(region % BLOCK_SIZE, 0);
        MemState {
            base,
            addr,
            region,
            requested: AtomicU64::new(Self::round(requested.min(region))),
            available: AtomicU64::new(region),
            preparation_cancelled: Mutex::new(false),
            preparation_changed: Condvar::new(),
            plugged: AtomicU64::new(0),
            blocks: (0..region / BLOCK_SIZE)
                .map(|_| AtomicBool::new(false))
                .collect(),
            announce: OnceLock::new(),
            grown_at: AtomicU64::new(u64::MAX),
            changed_at: AtomicU64::new(0),
            plugged_at: AtomicU64::new(0),
        }
    }

    fn round(bytes: u64) -> u64 {
        bytes / BLOCK_SIZE * BLOCK_SIZE
    }

    pub fn addr(&self) -> u64 {
        self.addr
    }

    pub fn base_bytes(&self) -> u64 {
        self.base
    }

    /// What the guest has right now: the base and what it has plugged.
    pub fn total_bytes(&self) -> u64 {
        self.base + self.plugged_bytes()
    }

    /// Whether the guest holds everything it has been offered.
    pub fn settled(&self) -> bool {
        self.plugged_bytes() == self.requested_bytes()
    }

    pub fn region_bytes(&self) -> u64 {
        self.region
    }

    pub fn requested_bytes(&self) -> u64 {
        self.requested
            .load(Ordering::Relaxed)
            .min(self.available.load(Ordering::Acquire))
    }

    pub(crate) fn defer_backing(&self) {
        self.available.store(0, Ordering::Release);
    }

    fn wait_for_backing(&self, timeout: std::time::Duration) -> std::io::Result<()> {
        if self.available.load(Ordering::Acquire) == self.region {
            return Ok(());
        }
        let deadline = std::time::Instant::now() + timeout;
        let mut cancelled = self
            .preparation_cancelled
            .lock()
            .expect("memory preparation poisoned");
        while self.available.load(Ordering::Acquire) != self.region {
            if *cancelled {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "machine stopped during memory preparation",
                ));
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "guest memory backing is not ready",
                ));
            }
            (cancelled, _) = self
                .preparation_changed
                .wait_timeout(cancelled, remaining)
                .expect("memory preparation poisoned");
        }
        Ok(())
    }

    /// Every block the guest plugs from here on, in the order it does, until
    /// the machine stops. For one listener; taken before the guest runs, or
    /// it misses the first.
    pub(crate) fn plugs(&self) -> Plugs {
        let (sender, receiver) = channel();
        self.announce
            .set(sender)
            .expect("a range has one listener for its plugs");
        Plugs(receiver)
    }

    /// Where a block is in guest memory.
    pub(crate) fn block_addr(&self, index: usize) -> u64 {
        self.addr + index as u64 * BLOCK_SIZE
    }

    /// Whether the guest holds a block now.
    pub(crate) fn holds(&self, index: usize) -> bool {
        self.blocks[index].load(Ordering::Acquire)
    }

    pub fn plugged_bytes(&self) -> u64 {
        self.plugged.load(Ordering::Relaxed)
    }

    /// Offers `bytes` of the range, rounded down to whole blocks and capped
    /// at the range. The guest reads it when told the configuration changed,
    /// so the caller raises that on the device's transport, holding it across
    /// both (`MemControl::request`).
    pub fn set_requested_bytes(&self, bytes: u64) -> u64 {
        let rounded = Self::round(bytes.min(self.region));
        self.requested.store(rounded, Ordering::Relaxed);
        rounded
    }

    /// The block index of `gpa`, if it is a block boundary inside the range.
    fn block_of(&self, gpa: u64) -> Option<usize> {
        if gpa < self.addr || gpa >= self.addr + self.region || !gpa.is_multiple_of(BLOCK_SIZE) {
            return None;
        }
        Some(((gpa - self.addr) / BLOCK_SIZE) as usize)
    }
}

/// The blocks a guest plugs, as it plugs them (`MemState::plugs`).
pub(crate) struct Plugs(Receiver<Option<usize>>);

impl Iterator for Plugs {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        self.0.recv().ok().flatten()
    }
}

/// The host's handle on the range: the state, and the transport that tells
/// the guest when the offer changed.
#[derive(Clone)]
pub struct MemControl {
    state: Arc<MemState>,
    transport: Arc<Mutex<VirtioMmio>>,
}

impl MemControl {
    pub(crate) fn backing_ready(&self, bytes: u64) {
        // Serialize publication and config reads with the device. Memory's
        // accessible prefix was published before this method was called.
        let mut transport = self
            .transport
            .lock()
            .expect("virtio-mem transport poisoned");
        let _cancelled = self
            .state
            .preparation_cancelled
            .lock()
            .expect("memory preparation poisoned");
        assert!(bytes <= self.state.region && bytes.is_multiple_of(BLOCK_SIZE));
        assert!(bytes >= self.state.available.load(Ordering::Acquire));
        self.state.available.store(bytes, Ordering::Release);
        self.state.preparation_changed.notify_all();
        transport.notify_config_change();
    }

    pub(crate) fn cancel_preparation(&self) {
        *self
            .state
            .preparation_cancelled
            .lock()
            .expect("memory preparation poisoned") = true;
        self.state.preparation_changed.notify_all();
        if let Some(plugs) = self.state.announce.get() {
            let _ = plugs.send(None);
        }
    }

    pub(crate) fn wait_for_backing(&self) -> std::io::Result<()> {
        self.state
            .wait_for_backing(std::time::Duration::from_secs(30))
    }
    pub fn new(state: Arc<MemState>, transport: Arc<Mutex<VirtioMmio>>) -> MemControl {
        MemControl { state, transport }
    }

    pub fn state(&self) -> &MemState {
        &self.state
    }

    /// Offers `bytes` of the range and tells the guest. Returns what was
    /// offered after rounding; the guest plugs or unplugs towards it in its
    /// own time, and `plugged_bytes` says how far it has got.
    pub fn request(&self, bytes: u64) -> u64 {
        let before = self.state.requested_bytes();
        // The same offer again is no offer: it would restart the clock that
        // says an unplug is stuck (`stuck`), and wake the guest's driver into
        // another pass at blocks it could not unplug a second ago.
        if Self::round_to_blocks(bytes.min(self.state.region_bytes())) == before {
            return before;
        }
        // The offer moves with the configuration's generation, under the
        // transport the guest reads both through. The driver reads the
        // 64-bit offer as two 32-bit halves and reads them again only if the
        // generation moved between: an offer stored before the transport
        // was taken could land between the halves with the generation not
        // yet moved, and a shrink from 0x1_0800_0000 to 0xf800_0000 read as
        // 128 MiB.
        let rounded = {
            let mut transport = self
                .transport
                .lock()
                .expect("virtio-mem transport poisoned");
            let rounded = self.state.set_requested_bytes(bytes);
            transport.notify_config_change();
            rounded
        };
        let now = monotonic_ms();
        self.state.changed_at.store(now, Ordering::Relaxed);
        if rounded > before {
            self.state.grown_at.store(now, Ordering::Relaxed);
        }
        tracing::info!(
            requested_mib = rounded >> 20,
            plugged_mib = self.state.plugged_bytes() >> 20,
            "virtio-mem offer"
        );
        rounded
    }

    fn round_to_blocks(bytes: u64) -> u64 {
        bytes / BLOCK_SIZE * BLOCK_SIZE
    }

    /// Whether the offer went up recently enough that it should not come
    /// down yet. A container that starts and does little leaves the guest
    /// quiet, and quiet is what a shrink waits for: without this the range
    /// went in for the start and out again within the same second, nine
    /// gigabytes each way, on every start of a quiet machine.
    pub fn held(&self) -> bool {
        let grown_at = self.state.grown_at.load(Ordering::Relaxed);
        grown_at != u64::MAX && monotonic_ms().saturating_sub(grown_at) < HOLD_AFTER_GROWTH_MS
    }

    /// Whether an unplug has been outstanding for longer than the driver
    /// takes to do one it can do (tens of milliseconds per gigabyte).
    pub fn stuck(&self) -> bool {
        let state = &self.state;
        state.requested_bytes() < state.plugged_bytes()
            && monotonic_ms().saturating_sub(state.changed_at.load(Ordering::Relaxed))
                > STUCK_AFTER_MS
    }

    /// Whether a growth has gone without a block plugged towards it for
    /// longer than the driver waits between tries at one it could not make
    /// yet, so that it never will: a growth the driver refuses outright
    /// (-ENOSPC) is not tried again until the offer changes.
    pub fn plug_stalled(&self) -> bool {
        let state = &self.state;
        let since = state
            .changed_at
            .load(Ordering::Relaxed)
            .max(state.plugged_at.load(Ordering::Relaxed));
        state.requested_bytes() > state.plugged_bytes()
            && monotonic_ms().saturating_sub(since) > PLUG_STALLED_AFTER_MS
    }

    /// Offers the whole range and waits, briefly, for the guest to hold it.
    ///
    /// For the moment before a container starts: what runs in it sizes
    /// itself from `MemTotal` as it comes up (a JVM's heap is a quarter of
    /// it by default), so the guest must show its whole size by then. A
    /// plug lands within tens of milliseconds of the offer; the wait is
    /// bounded so a guest that cannot plug delays the container by a beat
    /// rather than for good. Costs two loads when the guest is already full.
    pub fn plug_all(&self) {
        let region = self.state.region_bytes();
        if self.state.plugged_bytes() == region {
            return;
        }
        if self.state.requested_bytes() != region {
            self.request(region);
        }
        // The driver's own retry after a plug it could not do (a page array
        // it could not allocate while the base was still coming back) is
        // fifty seconds; a configuration change queues its work again at
        // once, so one is raised every hundred milliseconds of waiting.
        let deadline = std::time::Instant::now() + PLUG_ALL_WAIT;
        let mut poked = std::time::Instant::now();
        while self.state.plugged_bytes() != region && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
            if poked.elapsed() >= std::time::Duration::from_millis(100) {
                self.transport
                    .lock()
                    .expect("virtio-mem transport poisoned")
                    .notify_config_change();
                poked = std::time::Instant::now();
            }
        }
    }
}

/// How long a container start waits for the guest to plug everything: tens
/// of milliseconds when the base is free, longer when the balloon is on its
/// way back first.
const PLUG_ALL_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);
/// How long the size holds after it went up before a quiet guest shrinks.
/// Thirty seconds held the range in through the whole of a seven-second
/// install and the fifteen-second reading after it (3179 MiB on the M5
/// where 538 had read with no hold); ten still had the range half in at
/// that reading (861 against 621 at sixty); five is past a trivial
/// container's start-and-quiet, and a container every six seconds costs a
/// plug and an unplug each, about 130 ms of the kernel's time in the
/// background and 25 ms of the start.
const HOLD_AFTER_GROWTH_MS: u64 = 5_000;
/// How long an unplug may stay unfinished before it is given up.
const STUCK_AFTER_MS: u64 = 60_000;
/// How long a growth may go without a block plugged before it is given up:
/// past the driver's longest wait between tries at a plug it could not make
/// yet (-ENOMEM, -EBUSY: fifty seconds, doubling to five minutes), so a
/// growth it is still trying is never cut short.
const PLUG_STALLED_AFTER_MS: u64 = 330_000;

/// The process's monotonic milliseconds, which the range's clocks read.
pub(crate) fn monotonic_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let now = START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64;
    #[cfg(test)]
    let now = now + test_clock::skipped();
    now
}

/// Minutes passed in a test without waiting them, on the test's own thread.
#[cfg(test)]
pub(crate) mod test_clock {
    use std::cell::Cell;

    thread_local! {
        static SKIPPED: Cell<u64> = const { Cell::new(0) };
    }

    pub(crate) fn skip(ms: u64) {
        SKIPPED.with(|s| s.set(s.get() + ms));
    }

    pub(crate) fn skipped() -> u64 {
        SKIPPED.with(Cell::get)
    }
}

/// The base and the range for a guest of `total` bytes that boots on `base`.
///
/// The caller chooses the base (the CLI's native mode: two gigabytes). The kernel's
/// unmovable allocations (slab, page tables, the plugged blocks' own page
/// arrays at 1.56% of them, socket buffers) all come from it while the
/// range is onlined movable, and when it is short the kernel reclaims slab
/// node-wide to make room: an eighth (1.5 GiB of 12) cost an `npm ci` on
/// the guest's own disk 40% (7250/6780 ms against 5041/4982 plain and
/// 4793/5055 at a quarter, M5), its inodes and dentries thrashing, and
/// pnpm a tenth. A quarter reads the same as plain memory and costs 58 MiB
/// more at idle than an eighth (335 against 277); three movable to one is
/// also the kernel's own default ratio.
///
/// Every size. On a 4 GiB guest (an 8 GB M1) a quarter is a gigabyte, and
/// with the range's blocks all onlined movable the base held every
/// unmovable allocation of three package installs — the tree's 200k
/// dentries and inodes above all — and the kernel reclaimed slab from it on
/// every pass: the record's tree cases read ripgrep on the share at
/// 6.8 / 2.1 s / 242 ms and copy-tree at 12.6 / 20.4 / 20.9 s against
/// 5.8 s / 185 / 141 ms and 7.0 / 11.0 / 5.7 s with no range at all. The
/// answer is the kernel's own: the hotplug online policy `auto-movable`
/// at a ratio of one, the kernel's default by guest patch 0026 (the host
/// plugs the range before init runs, so a policy set from init was read
/// as set and never applied), so a plugged block onlines movable only
/// while movable memory is at most equal to the kernel-usable memory and
/// as ordinary memory otherwise. The same
/// 4 GiB guest then read 5.8 s / 199 / 146 ms and 6.6 / 8.7 / 7.6 s with
/// the range on; a 12 GiB guest with a 3 GiB base gets 3 GiB of its range
/// as kernel memory and the rest movable, and what it gives back at idle
/// is what it gave before. One rule for every size; a line at eight
/// gigabytes was measured beside it and dropped the same afternoon.
///
/// `LIGHTER_VIRTIO_MEM=0` gives the guest everything at boot, for the A/B;
/// `LIGHTER_VIRTIO_MEM=<MiB>` sets the base by hand.
pub fn split(total: u64, base: u64) -> (u64, u64) {
    let base = match std::env::var("LIGHTER_VIRTIO_MEM")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        Some(0) => return (total, 0),
        Some(mib) => mib << 20,
        None => base,
    };
    let base = base.div_ceil(BLOCK_SIZE) * BLOCK_SIZE;
    if base >= total {
        return (total, 0);
    }
    (base, total - base)
}

/// The device: one queue of requests, a configuration space, and the range.
pub struct Mem {
    state: Arc<MemState>,
}

impl Mem {
    pub fn new(state: Arc<MemState>) -> Mem {
        Mem { state }
    }

    /// Handles one request, returning the response's type and state.
    fn handle(&mut self, req: &[u8; REQ_LEN], mem: &GuestMemory) -> (u16, u16) {
        let kind = u16::from_le_bytes([req[0], req[1]]);
        let addr = u64::from_le_bytes(req[8..16].try_into().expect("8 bytes"));
        let count = u16::from_le_bytes([req[16], req[17]]) as usize;
        let Some(first) = self.state.block_of(addr) else {
            tracing::debug!(kind, addr, count, "virtio-mem: request outside the range");
            return (RESP_ERROR, 0);
        };
        let blocks = &self.state.blocks;
        if kind != REQ_UNPLUG_ALL && (count == 0 || first + count > blocks.len()) {
            tracing::debug!(kind, addr, count, "virtio-mem: request past the range");
            return (RESP_ERROR, 0);
        }
        let span = first..first + count;
        let held = |index: &usize| self.state.holds(*index);
        let hold = |span: std::ops::Range<usize>, on: bool| {
            for block in &blocks[span] {
                block.store(on, Ordering::Release);
            }
        };
        match kind {
            REQ_PLUG => {
                if (first + count) as u64 * BLOCK_SIZE
                    > self.state.available.load(Ordering::Acquire)
                {
                    return (RESP_NACK, 0);
                }
                if span.clone().any(|index| held(&index)) {
                    return (RESP_NACK, 0);
                }
                let plugged = self.state.plugged_bytes();
                let wanted = count as u64 * BLOCK_SIZE;
                if plugged + wanted > self.state.requested_bytes() {
                    return (RESP_NACK, 0);
                }
                hold(span.clone(), true);
                if let Some(plugs) = self.state.announce.get() {
                    // The listener going away only leaves the blocks to be
                    // backed as they are touched.
                    for index in span {
                        let _ = plugs.send(Some(index));
                    }
                }
                self.state.plugged.fetch_add(wanted, Ordering::Relaxed);
                self.state
                    .plugged_at
                    .store(monotonic_ms(), Ordering::Relaxed);
                (RESP_ACK, 0)
            }
            REQ_UNPLUG => {
                if !span.clone().all(|index| held(&index)) {
                    return (RESP_NACK, 0);
                }
                // Before the memory goes: a worker still backing the block
                // looks here, under the lock `retire` takes.
                hold(span, false);
                self.state
                    .plugged
                    .fetch_sub(count as u64 * BLOCK_SIZE, Ordering::Relaxed);
                let _ = mem.retire(addr, count as u64 * BLOCK_SIZE);
                (RESP_ACK, 0)
            }
            REQ_UNPLUG_ALL => {
                hold(0..blocks.len(), false);
                self.state.plugged.store(0, Ordering::Relaxed);
                let ready = self.state.available.load(Ordering::Acquire);
                if ready != 0 {
                    let _ = mem.retire(self.state.addr, ready);
                }
                (RESP_ACK, 0)
            }
            REQ_STATE => {
                let held = span.filter(held).count();
                let state = if held == 0 {
                    STATE_UNPLUGGED
                } else if held == count {
                    STATE_PLUGGED
                } else {
                    STATE_MIXED
                };
                (RESP_ACK, state)
            }
            other => {
                tracing::debug!(kind = other, "virtio-mem: unknown request");
                (RESP_ERROR, 0)
            }
        }
    }

    /// One request as the queue would carry it; the response's type.
    #[cfg(test)]
    pub(crate) fn handle_for_tests(&mut self, req: &[u8; REQ_LEN]) -> u16 {
        self.handle(req, &GuestMemory::detached()).0
    }

    fn drain(&mut self, queue: &mut Virtqueue, mem: &GuestMemory) -> bool {
        let mut used_any = false;
        while let Some(chain) = queue.pop(mem) {
            let head = chain.head();
            let mut request = [0u8; REQ_LEN];
            let mut have = 0usize;
            let mut response_at: Option<(u64, u32)> = None;
            for desc in chain {
                if desc.is_write_only() {
                    if response_at.is_none() {
                        response_at = Some((desc.addr, desc.len));
                    }
                    continue;
                }
                let take = (desc.len as usize).min(REQ_LEN - have);
                if take > 0 && mem.read(desc.addr, &mut request[have..have + take]).is_ok() {
                    have += take;
                }
            }
            let (kind, state) = if have == REQ_LEN {
                self.handle(&request, mem)
            } else {
                (RESP_ERROR, 0)
            };
            let mut written = 0u32;
            if let Some((addr, len)) = response_at {
                let mut resp = [0u8; RESP_LEN];
                resp[..2].copy_from_slice(&kind.to_le_bytes());
                resp[8..10].copy_from_slice(&state.to_le_bytes());
                let n = (len as usize).min(RESP_LEN);
                if mem.write(addr, &resp[..n]).is_ok() {
                    written = n as u32;
                }
            }
            queue.push_used(mem, head, written);
            used_any = true;
        }
        used_any
    }
}

impl VirtioDevice for Mem {
    fn device_type(&self) -> u32 {
        device_type::MEM
    }

    fn name(&self) -> &'static str {
        "mem"
    }

    fn features(&self) -> u64 {
        COMMON_FEATURES | F_UNPLUGGED_INACCESSIBLE
    }

    fn queue_count(&self) -> usize {
        1
    }

    /// `struct virtio_mem_config`: block size, node, padding, then the
    /// range's address and size, the usable size (the prepared prefix), what
    /// is plugged, and what is offered.
    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let mut config = [0u8; 56];
        config[0..8].copy_from_slice(&BLOCK_SIZE.to_le_bytes());
        config[16..24].copy_from_slice(&self.state.addr.to_le_bytes());
        config[24..32].copy_from_slice(&self.state.region.to_le_bytes());
        config[32..40].copy_from_slice(&self.state.available.load(Ordering::Acquire).to_le_bytes());
        config[40..48].copy_from_slice(&self.state.plugged_bytes().to_le_bytes());
        config[48..56].copy_from_slice(&self.state.requested_bytes().to_le_bytes());
        let start = offset as usize;
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = config.get(start + i).copied().unwrap_or(0);
        }
    }

    fn notify(&mut self, queue: u16, queues: &mut [Virtqueue], mem: &GuestMemory) -> Serviced {
        let Some(ring) = queues.get_mut(queue as usize) else {
            return Serviced::NONE;
        };
        let used_any = self.drain(ring, mem);
        Serviced::queue_if(queue, used_any)
    }

    /// A reset unplugs everything: the driver that comes back starts from
    /// nothing plugged, and so must the range on the host. Its plugs start
    /// over too, so a growth has had no time to stall.
    fn reset(&mut self) {
        for block in &self.state.blocks {
            block.store(false, Ordering::Release);
        }
        self.state.plugged.store(0, Ordering::Relaxed);
        self.state
            .plugged_at
            .store(monotonic_ms(), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backing_wait_requires_the_whole_range_and_shutdown_wakes_it() {
        use crate::irq::NullIrq;
        use std::time::Duration;

        let control = || {
            let state = Arc::new(MemState::new(
                1 << 30,
                1 << 30,
                2 * BLOCK_SIZE,
                2 * BLOCK_SIZE,
            ));
            state.defer_backing();
            let transport = Arc::new(Mutex::new(VirtioMmio::new(
                Box::new(Mem::new(state.clone())),
                Arc::new(GuestMemory::detached()),
                Arc::new(NullIrq),
            )));
            MemControl::new(state, transport)
        };
        let mem = control();
        mem.backing_ready(BLOCK_SIZE);
        assert_eq!(
            mem.state
                .wait_for_backing(Duration::ZERO)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::TimedOut
        );
        let waiter = mem.clone();
        let (sent, received) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || sent.send(waiter.wait_for_backing()).unwrap());
        assert!(received.recv_timeout(Duration::from_millis(20)).is_err());
        mem.backing_ready(2 * BLOCK_SIZE);
        received
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .unwrap();
        thread.join().unwrap();

        let mem = control();
        let waiter = mem.clone();
        let (sent, received) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || sent.send(waiter.wait_for_backing()).unwrap());
        assert!(received.recv_timeout(Duration::from_millis(20)).is_err());
        mem.cancel_preparation();
        assert_eq!(
            received
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::Interrupted
        );
        thread.join().unwrap();
    }

    #[test]
    fn the_base_is_whole_blocks_and_the_rest_is_the_range() {
        // Not through the environment: a parallel test may be reading it.
        if std::env::var_os("LIGHTER_VIRTIO_MEM").is_some() {
            return;
        }
        assert_eq!(split(46 << 30, 2 << 30), (2 << 30, 44 << 30));
        assert_eq!(split(6 << 30, 2 << 30), (2 << 30, 4 << 30));
        assert_eq!(
            split(6 << 30, (2 << 30) + 1),
            ((2 << 30) + BLOCK_SIZE, (4 << 30) - BLOCK_SIZE)
        );
        assert_eq!(split(2 << 30, 2 << 30), (2 << 30, 0));
        assert_eq!(split(1 << 30, 2 << 30), (1 << 30, 0));
    }

    #[test]
    fn unprepared_blocks_are_not_offered_or_pluggable() {
        let state = Arc::new(MemState::new(
            1 << 30,
            1 << 30,
            4 * BLOCK_SIZE,
            4 * BLOCK_SIZE,
        ));
        state.defer_backing();
        let mut device = Mem::new(state.clone());
        assert_eq!(state.requested_bytes(), 0);
        let mut request = [0u8; REQ_LEN];
        request[0..2].copy_from_slice(&REQ_PLUG.to_le_bytes());
        request[8..16].copy_from_slice(&state.addr().to_le_bytes());
        request[16..18].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(
            device.handle(&request, &GuestMemory::detached()).0,
            RESP_NACK
        );
        state.available.store(BLOCK_SIZE, Ordering::Release);
        assert_eq!(state.requested_bytes(), BLOCK_SIZE);
        assert_eq!(
            device.handle(&request, &GuestMemory::detached()).0,
            RESP_ACK
        );
        request[8..16].copy_from_slice(&(state.addr() + BLOCK_SIZE).to_le_bytes());
        assert_eq!(
            device.handle(&request, &GuestMemory::detached()).0,
            RESP_NACK
        );
        // A pressure reduction made during preparation stays effective when
        // more backing becomes ready; preparation must not overwrite targets.
        state.set_requested_bytes(0);
        state.available.store(4 * BLOCK_SIZE, Ordering::Release);
        assert_eq!(state.requested_bytes(), 0);
    }

    #[test]
    fn requested_is_whole_blocks_within_the_range() {
        let state = MemState::new(1 << 30, 1 << 30, 4 * BLOCK_SIZE, 3 * BLOCK_SIZE + 1);
        assert_eq!(state.requested_bytes(), 3 * BLOCK_SIZE);
        assert_eq!(state.set_requested_bytes(u64::MAX), 4 * BLOCK_SIZE);
        assert_eq!(state.set_requested_bytes(0), 0);
    }

    #[test]
    #[ignore = "requires a signed test binary and Hypervisor.framework"]
    fn a_blocks_backing_comes_with_its_plug_and_goes_with_its_unplug() {
        let base = 1 << 30;
        let range = 4 * BLOCK_SIZE;
        let state = Arc::new(MemState::new(base, base, range, range));
        let mut plugs = state.plugs();
        let mut device = Mem::new(state.clone());
        let mut memory = GuestMemory::new(Arc::new(lighter_hv::Vm::create().unwrap()));
        memory.reserve_demand_region(base, range as usize).unwrap();
        let mut ask = |kind: u16, block: usize| {
            let mut request = [0u8; REQ_LEN];
            request[..2].copy_from_slice(&kind.to_le_bytes());
            request[8..16].copy_from_slice(&state.block_addr(block).to_le_bytes());
            request[16..18].copy_from_slice(&1u16.to_le_bytes());
            assert_eq!(device.handle(&request, &memory).0, RESP_ACK);
        };
        let back = |block: usize| {
            memory
                .prepare(state.block_addr(block), BLOCK_SIZE as usize, || {
                    state.holds(block)
                })
                .unwrap() as u64
        };
        // Out of order, as the guest may; the blocks between cost nothing.
        ask(REQ_PLUG, 2);
        assert_eq!(plugs.next(), Some(2));
        assert_eq!(back(2), BLOCK_SIZE);
        assert_eq!(memory.release(base, 2 * BLOCK_SIZE).unwrap(), 0);
        // Unplugged, nothing of it is left, and plugged again it is backed
        // again.
        ask(REQ_UNPLUG, 2);
        assert_eq!(memory.release(base, range).unwrap(), 0);
        ask(REQ_PLUG, 2);
        assert_eq!(plugs.next(), Some(2));
        assert_eq!(back(2), BLOCK_SIZE);
        // Gone before the worker came to it: left alone.
        ask(REQ_PLUG, 0);
        ask(REQ_UNPLUG, 0);
        assert_eq!(plugs.next(), Some(0));
        assert_eq!(back(0), 0);
        ask(REQ_UNPLUG_ALL, 0);
        assert_eq!(memory.release(base, range).unwrap(), 0);
    }

    #[test]
    fn plug_and_unplug_track_the_blocks() {
        let state = std::sync::Arc::new(MemState::new(
            1 << 30,
            1 << 30,
            4 * BLOCK_SIZE,
            2 * BLOCK_SIZE,
        ));
        let mut dev = Mem::new(state.clone());
        let mem = GuestMemory::detached();
        let req = |kind: u16, addr: u64, count: u16| {
            let mut r = [0u8; REQ_LEN];
            r[..2].copy_from_slice(&kind.to_le_bytes());
            r[8..16].copy_from_slice(&addr.to_le_bytes());
            r[16..18].copy_from_slice(&count.to_le_bytes());
            r
        };
        assert_eq!(dev.handle(&req(REQ_PLUG, 1 << 30, 2), &mem), (RESP_ACK, 0));
        assert_eq!(state.plugged_bytes(), 2 * BLOCK_SIZE);
        // Past what was offered.
        assert_eq!(
            dev.handle(&req(REQ_PLUG, (1 << 30) + 2 * BLOCK_SIZE, 1), &mem),
            (RESP_NACK, 0)
        );
        assert_eq!(
            dev.handle(&req(REQ_STATE, 1 << 30, 4), &mem),
            (RESP_ACK, STATE_MIXED)
        );
        assert_eq!(
            dev.handle(&req(REQ_STATE, 1 << 30, 2), &mem),
            (RESP_ACK, STATE_PLUGGED)
        );
        assert_eq!(
            dev.handle(&req(REQ_UNPLUG, 1 << 30, 1), &mem),
            (RESP_ACK, 0)
        );
        assert_eq!(state.plugged_bytes(), BLOCK_SIZE);
        // Outside the range, or off a block boundary.
        assert_eq!(
            dev.handle(&req(REQ_PLUG, 1 << 20, 1), &mem),
            (RESP_ERROR, 0)
        );
        assert_eq!(
            dev.handle(&req(REQ_PLUG, (1 << 30) + 4096, 1), &mem),
            (RESP_ERROR, 0)
        );
        assert_eq!(
            dev.handle(&req(REQ_UNPLUG_ALL, 1 << 30, 0), &mem),
            (RESP_ACK, 0)
        );
        assert_eq!(state.plugged_bytes(), 0);
    }

    fn control_over(state: &Arc<MemState>) -> MemControl {
        use crate::irq::NullIrq;
        let transport = Arc::new(Mutex::new(VirtioMmio::new(
            Box::new(Mem::new(state.clone())),
            Arc::new(GuestMemory::detached()),
            Arc::new(NullIrq),
        )));
        MemControl::new(state.clone(), transport)
    }

    fn plug(state: &Arc<MemState>, block: u64) -> (u16, u16) {
        let mut r = [0u8; REQ_LEN];
        r[..2].copy_from_slice(&REQ_PLUG.to_le_bytes());
        r[8..16].copy_from_slice(&(state.addr() + block * BLOCK_SIZE).to_le_bytes());
        r[16..18].copy_from_slice(&1u16.to_le_bytes());
        Mem::new(state.clone()).handle(&r, &GuestMemory::detached())
    }

    /// The guest reads the offer in two halves and trusts them when the
    /// configuration's generation did not move between: so the offer may
    /// only change while the transport is held, together with the
    /// generation. Held here, an offer made meanwhile must not show.
    #[test]
    fn an_offer_moves_only_with_the_generation() {
        let state = Arc::new(MemState::new(
            1 << 30,
            1 << 30,
            64 * BLOCK_SIZE,
            33 * BLOCK_SIZE,
        ));
        let control = control_over(&state);
        let transport = control.transport.clone();
        let held = transport.lock().unwrap();
        let offering = {
            let control = control.clone();
            std::thread::spawn(move || control.request(31 * BLOCK_SIZE))
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(state.requested_bytes(), 33 * BLOCK_SIZE);
        drop(held);
        assert_eq!(offering.join().unwrap(), 31 * BLOCK_SIZE);
        assert_eq!(state.requested_bytes(), 31 * BLOCK_SIZE);
    }

    /// A growth the guest plugs nothing towards for longer than its driver's
    /// longest wait between tries has stalled; one it is still plugging
    /// towards, or one just made, has not.
    #[test]
    fn a_growth_with_no_block_plugged_for_long_has_stalled() {
        let state = Arc::new(MemState::new(1 << 30, 1 << 30, 8 * BLOCK_SIZE, 0));
        let control = control_over(&state);
        control.request(4 * BLOCK_SIZE);
        assert!(!control.plug_stalled());
        test_clock::skip(PLUG_STALLED_AFTER_MS - 1_000);
        assert!(!control.plug_stalled());
        // A block plugged is progress: the wait starts again from it.
        assert_eq!(plug(&state, 0), (RESP_ACK, 0));
        test_clock::skip(PLUG_STALLED_AFTER_MS - 1_000);
        assert!(!control.plug_stalled());
        test_clock::skip(2_000);
        assert!(control.plug_stalled());
        // Taken back to what is plugged, it is no longer a growth.
        control.request(state.plugged_bytes());
        assert!(!control.plug_stalled());
        // Nor is a shrink, however long it waits.
        control.request(0);
        test_clock::skip(2 * PLUG_STALLED_AFTER_MS);
        assert!(!control.plug_stalled());
    }
}
