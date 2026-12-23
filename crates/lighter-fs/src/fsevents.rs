//! Host filesystem changes used to invalidate guest caches.
//!
//! The observer maps ordinary paths to inode and name invalidations. Loss of
//! event detail requests a complete share reset; a moved watch root also
//! selects conservative cache leases until the VM restarts.
//!
//! FSEvents coalesces changes and can deliver them late under load. Its
//! requested latency is not a delivery deadline. The cache policy therefore
//! caps leases independently of notifications. IgnoreSelf suppresses writes
//! made by this process on behalf of the guest, avoiding invalidation of the
//! guest's own package-install cache.
//!
//! The stream's callback only takes the events down; a thread of the
//! watcher's own looks each path up and tells the observer. macOS holds a
//! bounded number of events for a listener and drops their detail when it is
//! slow to take them, and each loss resets the guest's caches: `git worktree
//! add` in a loop did it over a hundred times in twenty seconds. Under enough
//! load macOS drops detail for any listener, so this makes a reset rarer and
//! nothing may depend on there being none. Changes that arrive while the
//! observer is busy are merged by path, which saves most of its work.

use std::collections::HashMap;
use std::ffi::{OsStr, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

/// Opaque Core Foundation and Core Services types. Only ever held as pointers.
#[allow(non_camel_case_types)]
type CFRef = *const c_void;
#[allow(non_camel_case_types)]
type FSEventStreamRef = *mut c_void;

type FSEventStreamCallback = extern "C" fn(
    stream: FSEventStreamRef,
    info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    event_ids: *const u64,
);

#[repr(C)]
struct FSEventStreamContext {
    version: i64,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW: u64 = 0xFFFF_FFFF_FFFF_FFFF;
/// Deliver events as `CFStringRef` paths, watch the directory recursively, and
/// report the deepest path involved rather than the watched root.
const K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER: u32 = 0x0000_0002;
const K_FS_EVENT_STREAM_CREATE_FLAG_WATCH_ROOT: u32 = 0x0000_0004;
/// Do not report changes this process made.
///
/// Load-bearing rather than an optimization: the guest's writes reach the disk
/// through this process, so without it a package install inside the container
/// would look like furious host activity and switch off the very caching that
/// makes it fast.
const K_FS_EVENT_STREAM_CREATE_FLAG_IGNORE_SELF: u32 = 0x0000_0008;
const K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS: u32 = 0x0000_0010;

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        allocator: CFRef,
        callback: FSEventStreamCallback,
        context: *const FSEventStreamContext,
        paths_to_watch: CFRef,
        since_when: u64,
        latency: f64,
        flags: u32,
    ) -> FSEventStreamRef;
    fn FSEventStreamSetDispatchQueue(stream: FSEventStreamRef, queue: *mut c_void);
    fn FSEventStreamStart(stream: FSEventStreamRef) -> u8;
    fn FSEventStreamStop(stream: FSEventStreamRef);
    fn FSEventStreamInvalidate(stream: FSEventStreamRef);
    fn FSEventStreamRelease(stream: FSEventStreamRef);

    fn CFStringCreateWithBytes(
        allocator: CFRef,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external_representation: u8,
    ) -> CFRef;
    fn CFArrayCreate(
        allocator: CFRef,
        values: *const CFRef,
        num_values: isize,
        callbacks: *const c_void,
    ) -> CFRef;
    fn CFRelease(cf: CFRef);
    fn CFStringGetCString(string: CFRef, buffer: *mut u8, buffer_size: isize, encoding: u32) -> u8;

    static kCFTypeArrayCallBacks: c_void;

    fn dispatch_queue_create(label: *const i8, attr: *mut c_void) -> *mut c_void;
    fn dispatch_release(object: *mut c_void);
    fn dispatch_sync_f(queue: *mut c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

/// What a watcher does with each changed path.
pub trait Observer: Send + Sync {
    /// `flags` are the event's `kFSEventStreamEventFlag*` word, which
    /// [`flag`] names the parts of.
    fn changed(&self, path: &Path, flags: u32);
    /// Individual paths are no longer a complete account of the changes.
    fn rescan(&self, path: &Path, root_changed: bool);
}

/// The per-item `kFSEventStreamEventFlag*` bits, from FSEvents.h. Several
/// changes to one path inside the stream's latency arrive as one event with
/// every bit set, so they say what may have happened, not in what order.
pub mod flag {
    pub const ITEM_CREATED: u32 = 0x100;
    pub const ITEM_REMOVED: u32 = 0x200;
    pub const ITEM_INODE_META_MOD: u32 = 0x400;
    pub const ITEM_RENAMED: u32 = 0x800;
    pub const ITEM_MODIFIED: u32 = 0x1000;
    pub const ITEM_CHANGE_OWNER: u32 = 0x4000;
    pub const ITEM_XATTR_MOD: u32 = 0x8000;
    pub const ITEM_IS_DIR: u32 = 0x20000;
}

/// How many changed paths may wait for the observer. Past this the detail is
/// given up for one rescan, which is what macOS does with a listener's backlog;
/// a path is some hundred bytes, so this bounds the memory to a few tens of MiB.
const BACKLOG: usize = 128 * 1024;

/// Events taken from FSEvents and not yet given to the observer.
#[derive(Default)]
struct Pending {
    /// Each changed path once, in the order first heard of, with the flags of
    /// all its events: what FSEvents itself does with changes that fall within
    /// its latency. The observer reads what the path holds now, so once is
    /// enough.
    paths: Vec<(PathBuf, u32)>,
    index: HashMap<PathBuf, usize>,
    rescan: Option<Rescan>,
    stopped: bool,
}

/// Detail was lost at `path`, or the watched root itself moved.
struct Rescan {
    path: PathBuf,
    root_changed: bool,
}

impl Pending {
    fn changed(&mut self, path: &Path, flags: u32) {
        if let Some(&at) = self.index.get(path) {
            self.paths[at].1 |= flags;
            return;
        }
        if self.paths.len() >= BACKLOG {
            self.paths.clear();
            self.index.clear();
            self.lost(path, false);
        }
        self.index.insert(path.to_path_buf(), self.paths.len());
        self.paths.push((path.to_path_buf(), flags));
    }

    /// Several losses before the observer hears of one are one loss.
    fn lost(&mut self, path: &Path, root_changed: bool) {
        self.rescan
            .get_or_insert_with(|| Rescan {
                path: path.to_path_buf(),
                root_changed: false,
            })
            .root_changed |= root_changed;
    }

    fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.rescan.is_none()
    }
}

/// Between the stream's callback, which fills it, and the watcher's thread.
#[derive(Default)]
struct Inbox {
    pending: Mutex<Pending>,
    filled: Condvar,
}

impl Inbox {
    /// Gives the observer everything that arrives, until the watcher stops.
    fn serve(&self, observer: &dyn Observer) {
        loop {
            let batch = {
                let mut pending = self.pending.lock().expect("fs events poisoned");
                while pending.is_empty() && !pending.stopped {
                    pending = self.filled.wait(pending).expect("fs events poisoned");
                }
                if pending.stopped {
                    return;
                }
                std::mem::take(&mut *pending)
            };
            // First, as it withdraws everything: the changes heard of before
            // the loss are then told on top of it, and lose nothing.
            if let Some(rescan) = batch.rescan {
                observer.rescan(&rescan.path, rescan.root_changed);
            }
            for (path, flags) in &batch.paths {
                observer.changed(path, *flags);
            }
        }
    }

    fn stop(&self) {
        self.pending.lock().expect("fs events poisoned").stopped = true;
        self.filled.notify_one();
    }
}

/// A running FSEvents stream.
///
/// Dropping it stops the stream and releases the queue, in that order — the
/// callback may be running on the queue at the moment of the drop, and
/// releasing the queue first would free it out from under the callback. The
/// thread ends after both, with nothing left to fill its inbox.
pub struct Watcher {
    stream: FSEventStreamRef,
    queue: *mut c_void,
    /// The callback holds a raw pointer into it.
    inbox: Arc<Inbox>,
    observing: Option<std::thread::JoinHandle<()>>,
}

// SAFETY: every field is only touched on drop, and FSEvents' own operations are
// documented as safe to call from any thread once the stream has a queue.
unsafe impl Send for Watcher {}
unsafe impl Sync for Watcher {}

extern "C" fn on_events(
    _stream: FSEventStreamRef,
    info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const u32,
    _event_ids: *const u64,
) {
    if info.is_null() || num_events == 0 {
        return;
    }
    // SAFETY: `info` is the `Inbox` inside the `Arc` the `Watcher` holds until
    // no callback can run.
    let inbox = unsafe { &*(info as *const Inbox) };
    // With kFSEventStreamCreateFlagUseCFTypes unset, the paths arrive as a
    // plain C array of C strings, which is simpler to walk than a CFArray.
    let paths = event_paths as *const *const i8;
    let mut pending = inbox.pending.lock().expect("fs events poisoned");
    for index in 0..num_events {
        // SAFETY: FSEvents guarantees `num_events` valid entries.
        let raw = unsafe { *paths.add(index) };
        if raw.is_null() {
            continue;
        }
        // SAFETY: each entry is a NUL-terminated path owned by the caller for
        // the duration of this callback.
        let bytes = unsafe { std::ffi::CStr::from_ptr(raw) }.to_bytes();
        let path = Path::new(OsStr::from_bytes(bytes));
        // SAFETY: FSEvents supplies one flag word per event.
        let flags = unsafe { *event_flags.add(index) };
        // MustScanSubDirs, UserDropped, KernelDropped, EventIdsWrapped and
        // RootChanged all invalidate the assumption that every changed file
        // has its own event. A directory notification alone cannot withdraw
        // the cached contents or negative dentries below it.
        if flags & 0x2f != 0 {
            pending.lost(path, flags & 0x20 != 0);
        }
        pending.changed(path, flags);
    }
    drop(pending);
    inbox.filled.notify_one();
}

impl Watcher {
    /// Starts watching `root` and everything under it.
    ///
    /// `latency` is how long FSEvents may coalesce events before delivering
    /// them. It is the floor on how quickly the guest can be told to stop
    /// trusting its cache, so it is set small and paid for in wakeups.
    /// Service backlog can delay delivery beyond this coalescing interval.
    pub fn start(
        root: &Path,
        latency: std::time::Duration,
        observer: Box<dyn Observer>,
    ) -> Result<Watcher, String> {
        let inbox = Arc::new(Inbox::default());
        let path = root.to_string_lossy();

        // SAFETY: a UTF-8 byte range of the stated length, and a null allocator
        // meaning the default. The returned string is released below.
        let cf_path = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                path.as_bytes().as_ptr(),
                path.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        if cf_path.is_null() {
            return Err(format!(
                "{} is not a path Core Foundation accepts",
                root.display()
            ));
        }
        // SAFETY: a one-element array of the CFString just created, with Core
        // Foundation's own retain/release callbacks.
        let paths = unsafe {
            CFArrayCreate(
                std::ptr::null(),
                &cf_path,
                1,
                &kCFTypeArrayCallBacks as *const c_void,
            )
        };
        // SAFETY: the array retained it; our own reference is done with.
        unsafe { CFRelease(cf_path) };
        if paths.is_null() {
            return Err("could not build the watch list".into());
        }

        let context = FSEventStreamContext {
            version: 0,
            info: Arc::as_ptr(&inbox) as *mut c_void,
            retain: std::ptr::null(),
            release: std::ptr::null(),
            copy_description: std::ptr::null(),
        };

        // SAFETY: all arguments are valid for the duration of the call, and the
        // context's `info` outlives the stream because the `Watcher` holds the
        // `Arc` it points into.
        let stream = unsafe {
            FSEventStreamCreate(
                std::ptr::null(),
                on_events,
                &context,
                paths,
                K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW,
                latency.as_secs_f64(),
                K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER
                    | K_FS_EVENT_STREAM_CREATE_FLAG_WATCH_ROOT
                    | K_FS_EVENT_STREAM_CREATE_FLAG_IGNORE_SELF
                    | K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS,
            )
        };
        // SAFETY: the stream retained the array.
        unsafe { CFRelease(paths) };
        if stream.is_null() {
            return Err("FSEvents refused to create a stream".into());
        }

        let observing = {
            let inbox = inbox.clone();
            std::thread::Builder::new()
                .name("lighter-fs-events".into())
                .spawn(move || inbox.serve(&*observer))
        };
        let observing = match observing {
            Ok(observing) => observing,
            Err(why) => {
                // SAFETY: a created stream, with no queue and never started.
                unsafe { FSEventStreamRelease(stream) };
                return Err(format!("no thread to hear file changes on: {why}"));
            }
        };

        // A serial dispatch queue rather than a run loop: a run loop needs a
        // thread that does nothing but turn it, and the callback here is short
        // enough that serializing it costs nothing.
        let label = c"com.lighter.fs.events";
        // SAFETY: a static NUL-terminated label and a null attribute, which
        // means a serial queue.
        let queue = unsafe { dispatch_queue_create(label.as_ptr(), std::ptr::null_mut()) };
        // SAFETY: a live stream and a live queue.
        unsafe { FSEventStreamSetDispatchQueue(stream, queue) };
        // SAFETY: a live stream with a queue set.
        if unsafe { FSEventStreamStart(stream) } == 0 {
            // SAFETY: a created but unstarted stream.
            unsafe {
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                dispatch_release(queue);
            }
            inbox.stop();
            let _ = observing.join();
            return Err("FSEvents refused to start the stream".into());
        }

        tracing::debug!(root = %root.display(), "watching the host for changes");
        Ok(Watcher {
            stream,
            queue,
            inbox,
            observing: Some(observing),
        })
    }
}

extern "C" fn nothing(_: *mut c_void) {}

impl Drop for Watcher {
    fn drop(&mut self) {
        // The order is the whole of this function, and getting it wrong is a
        // use-after-free that presents as an occasional SIGBUS in whichever
        // test happened to rename a file.
        //
        // `FSEventStreamInvalidate` promises that no *further* callback will be
        // dispatched. It promises nothing about one that is already running,
        // and that one holds a pointer into `inbox` — which this `Drop`
        // is about to release. So after invalidating, we push an empty piece of
        // work through the queue and wait for it: the queue is serial, so when
        // that returns, any callback ahead of it has finished.
        //
        // Only then may the queue be released, and only then may the fields
        // drop — which they do after this function returns, by which point
        // nothing can be looking at them.
        // SAFETY: a live stream and a live serial queue that this type owns.
        unsafe {
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            FSEventStreamRelease(self.stream);
            dispatch_sync_f(self.queue, std::ptr::null_mut(), nothing);
            dispatch_release(self.queue);
        }
        self.inbox.stop();
        if let Some(observing) = self.observing.take() {
            let _ = observing.join();
        }
    }
}

/// Unused, but kept declared: `CFStringGetCString` is the fallback path if a
/// future flag change makes FSEvents deliver CFStrings instead of C strings.
#[allow(dead_code)]
fn cf_string_unused() -> u8 {
    // SAFETY: never called; exists so the declaration is checked by the linker.
    unsafe { CFStringGetCString(std::ptr::null(), std::ptr::null_mut(), 0, 0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;

    #[derive(Clone, Default)]
    struct Heard(Arc<Mutex<Vec<String>>>);

    impl Observer for Heard {
        fn changed(&self, path: &Path, flags: u32) {
            let line = format!("{} {flags:#x}", path.display());
            self.0.lock().unwrap().push(line);
        }
        fn rescan(&self, _: &Path, root_changed: bool) {
            let line = if root_changed { "moved" } else { "rescan" };
            self.0.lock().unwrap().push(line.into());
        }
    }

    /// Calls the stream's callback as FSEvents would.
    fn deliver(inbox: &Inbox, events: &[(&CStr, u32)]) {
        let mut paths: Vec<_> = events.iter().map(|(path, _)| path.as_ptr()).collect();
        let flags: Vec<_> = events.iter().map(|(_, flags)| *flags).collect();
        on_events(
            std::ptr::null_mut(),
            inbox as *const Inbox as *mut c_void,
            paths.len(),
            paths.as_mut_ptr().cast(),
            flags.as_ptr(),
            std::ptr::null(),
        );
    }

    /// What an observer is told of everything waiting in `inbox`.
    fn told(inbox: &Inbox) -> Vec<String> {
        struct Once<'a>(&'a Inbox, Heard);
        impl Observer for Once<'_> {
            fn changed(&self, path: &Path, flags: u32) {
                self.1.changed(path, flags);
                self.0.stop();
            }
            fn rescan(&self, path: &Path, root_changed: bool) {
                self.1.rescan(path, root_changed);
            }
        }
        let heard = Heard::default();
        inbox.serve(&Once(inbox, heard.clone()));
        let lines = heard.0.lock().unwrap();
        lines.clone()
    }

    #[test]
    fn lost_event_detail_requests_one_rescan() {
        for flag in [1, 2, 4, 8, 32, 0x1000, 0x10] {
            let inbox = Inbox::default();
            deliver(&inbox, &[(c"/s/a", flag), (c"/s/b", flag)]);
            deliver(&inbox, &[(c"/s/c", flag)]);
            let mut expected = match flag {
                32 => vec!["moved".to_string()],
                _ if flag & 0x2f != 0 => vec!["rescan".to_string()],
                _ => vec![],
            };
            expected.extend(["a", "b", "c"].map(|name| format!("/s/{name} {flag:#x}")));
            assert_eq!(told(&inbox), expected, "flags={flag}");
        }
    }

    /// The root moving is not forgotten for an ordinary loss before it.
    #[test]
    fn a_moved_root_outlasts_a_loss_it_is_merged_with() {
        let inbox = Inbox::default();
        deliver(&inbox, &[(c"/s", 1), (c"/s", 32)]);
        assert_eq!(told(&inbox), ["moved", "/s 0x21"]);
    }

    #[test]
    fn a_path_that_keeps_changing_is_told_of_once() {
        let inbox = Inbox::default();
        deliver(&inbox, &[(c"/s/a", flag::ITEM_CREATED), (c"/s/b", 0x1000)]);
        deliver(&inbox, &[(c"/s/a", flag::ITEM_MODIFIED)]);
        assert_eq!(told(&inbox), ["/s/a 0x1100", "/s/b 0x1000"]);
    }

    #[test]
    fn a_backlog_past_its_bound_becomes_one_rescan() {
        let mut pending = Pending::default();
        for n in 0..BACKLOG + 2 {
            pending.changed(Path::new(&format!("/s/{n}")), 0x1000);
        }
        assert!(pending.rescan.is_some());
        assert_eq!(pending.paths.len(), 2, "what came after the loss is kept");
    }

    /// A slow observer holds up neither the stream nor the watcher's end.
    #[test]
    fn the_callback_does_not_wait_for_the_observer() {
        struct Stuck(Mutex<std::sync::mpsc::Receiver<()>>);
        impl Observer for Stuck {
            fn changed(&self, _: &Path, _: u32) {
                let _ = self.0.lock().unwrap().recv();
            }
            fn rescan(&self, _: &Path, _: bool) {}
        }
        let (release, held) = std::sync::mpsc::channel();
        let inbox = Arc::new(Inbox::default());
        let serving = {
            let inbox = inbox.clone();
            std::thread::spawn(move || inbox.serve(&Stuck(Mutex::new(held))))
        };
        deliver(&inbox, &[(c"/s/a", 0x1000)]);
        while !inbox.pending.lock().unwrap().is_empty() {
            std::thread::yield_now();
        }
        // The observer is in the middle of `a` now, and stays there.
        deliver(&inbox, &[(c"/s/b", 0x1000)]);
        assert_eq!(inbox.pending.lock().unwrap().paths.len(), 1);
        inbox.stop();
        drop(release);
        serving.join().unwrap();
    }
}
