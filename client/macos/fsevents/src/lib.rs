#![deny(unsafe_code)]
//! Standalone scan hints for a single local root. Not wired to the daemon session.
//!
//! Owner contract (nothing here is enforced by Core yet):
//! - **Authoritative root.** `Watch::start` resolves the input once. The canonical path and its
//!   device/inode (`Watch::root`) are the enrolled root; owners must configure, display and
//!   fence against that, not the input. The input is kept only to detect later retargeting. If
//!   either path stops naming the enrolled directory (rename, delete, ancestor or alias
//!   retarget, a volume mounted beneath the root) the watch stops with `RootInvalidated`.
//!   It never rebinds to a replacement; a new enrollment needs explicit owner revalidation.
//! - **Reconcile until confirmed.** `Changes::wait` returns a `Pass`. Only `Pass::succeeded`
//!   clears the need to reconcile. A failed or dropped pass is retried with bounded backoff
//!   without waiting for another FSEvents callback. A periodic full reconciliation backstops
//!   silent gaps (FSEvents is not an audit log). `Pass::failed(Terminal)` stops for good.
//! - **Terminal reasons.** The first terminal reason wins. A `Pass` already returned cannot be
//!   revoked by a stop; the owner must use an independently cancellable, session-bound worker,
//!   and must call `Pass::verify_root` before publishing, since root identity checks are
//!   snapshots and native invalidation is delivered asynchronously.
//! - **Not covered here.** Mounts that appear under the root during a pass, traversal fencing,
//!   and request-bound cancellation of a Core pass remain Core/integration gates.

use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs,
    io::{self, ErrorKind},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    ptr,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

/// Caps how long a pending request can be held for batching, measured from the first request.
/// It does not bound FSEvents delivery or shutdown latency.
const COALESCE: Duration = Duration::from_millis(100);
const NATIVE_LATENCY_SECONDS: f64 = 0.1;
const SINCE_NOW: u64 = u64::MAX;
const WATCH_ROOT: u32 = 0x04;
const HISTORY_DONE: u32 = 0x10;
const ROOT_CHANGED: u32 = 0x20;
const MOUNT: u32 = 0x40;
const UNMOUNT: u32 = 0x80;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    Requested,
    /// The enrolled root can no longer be trusted; owner revalidation is required.
    RootInvalidated,
    /// The owner reported a non-retryable pass failure.
    PassFailed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    /// Transient (for example lock contention or I/O): retry with backoff.
    Retryable,
    /// Do not retry automatically.
    Terminal,
}

pub struct Config {
    /// Full reconciliation interval after the last successful pass, even with no events.
    pub reconcile_every: Duration,
    pub retry_min: Duration,
    pub retry_max: Duration,
    /// Idle root revalidation interval. Alias retargets produce no native event.
    pub revalidate_every: Duration,
}

impl Config {
    fn skip_native_start(&self) -> bool {
        false
    }
    fn created(&mut self, _: &Arc<Mailbox>) {}
    fn started(&mut self) {}
}

impl Default for Config {
    fn default() -> Self {
        Self {
            reconcile_every: Duration::from_secs(600),
            retry_min: Duration::from_secs(1),
            retry_max: Duration::from_secs(300),
            revalidate_every: Duration::from_secs(5),
        }
    }
}

struct Pending {
    due: Option<Instant>,
    stopped: Option<StopReason>,
    /// Earliest time a retry (or anything else) may start after a failure.
    not_before: Option<Instant>,
    backstop: Instant,
    failures: u32,
    #[cfg(test)]
    parked: usize,
}

struct Mailbox {
    pending: Mutex<Pending>,
    ready: Condvar,
    reconcile_every: Duration,
    retry_min: Duration,
    retry_max: Duration,
    #[cfg(test)]
    hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Mailbox {
    fn new(config: &Config) -> Self {
        Self {
            pending: Mutex::new(Pending {
                due: None,
                stopped: None,
                not_before: None,
                backstop: Instant::now() + config.reconcile_every,
                failures: 0,
                #[cfg(test)]
                parked: 0,
            }),
            ready: Condvar::new(),
            reconcile_every: config.reconcile_every,
            retry_min: config.retry_min,
            retry_max: config.retry_max.max(config.retry_min),
            #[cfg(test)]
            hook: Mutex::new(None),
        }
    }

    fn stop(&self, reason: StopReason) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.stopped.get_or_insert(reason);
        pending.due = None;
        self.ready.notify_all();
    }

    fn dirty(&self, due: Instant) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.stopped.is_none() {
            // New events never pull a retry ahead of its backoff.
            let due = pending
                .not_before
                .map_or(due, |not_before| due.max(not_before));
            let first = pending.due.get_or_insert(due);
            *first = (*first).min(due);
            self.ready.notify_one();
        }
    }

    fn events(&self, flags: &[u32]) {
        #[cfg(test)]
        if let Some(hook) = self.hook.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            hook();
        }
        // Root moves, deletes and any mount/unmount at or under the root require explicit owner
        // revalidation, not a scan of whatever is there now.
        if flags
            .iter()
            .any(|f| f & (ROOT_CHANGED | MOUNT | UNMOUNT) != 0)
        {
            self.stop(StopReason::RootInvalidated);
        } else if flags.iter().any(|f| *f != HISTORY_DONE) {
            // Ordinary events, missed history, drops and unknown flags all mean full rescan.
            self.dirty(Instant::now() + COALESCE);
        }
    }

    fn finish(&self, outcome: Result<(), Failure>) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.stopped.is_some() {
            return;
        }
        let now = Instant::now();
        match outcome {
            Ok(()) => {
                pending.failures = 0;
                pending.not_before = None;
                pending.backstop = now + self.reconcile_every;
            }
            Err(Failure::Retryable) => {
                pending.failures = pending.failures.saturating_add(1);
                let shift = (pending.failures - 1).min(20);
                let backoff = self
                    .retry_min
                    .saturating_mul(1 << shift)
                    .min(self.retry_max);
                let retry = now + backoff;
                pending.not_before = Some(retry);
                // Retry independently of new callbacks, but not before the backoff ends.
                pending.due = Some(pending.due.map_or(retry, |due| due.max(retry)));
                self.ready.notify_one();
            }
            Err(Failure::Terminal) => {
                drop(pending);
                self.stop(StopReason::PassFailed);
            }
        }
    }
}

/// The enrolled root: canonical path plus identity, and the input used to detect retargeting.
#[derive(Debug)]
pub struct Root {
    input: PathBuf,
    canonical: PathBuf,
    dev: u64,
    ino: u64,
}

impl Root {
    fn enroll(root: &Path) -> io::Result<Self> {
        if root.as_os_str().is_empty() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "expected a non-empty directory path",
            ));
        }
        // A trailing slash would make symlink_metadata follow the final component. Anchor
        // relative input now so a later working-directory change cannot rebind it.
        let input: PathBuf = if root.is_absolute() {
            root.components().collect()
        } else {
            std::env::current_dir()?.join(root).components().collect()
        };
        let before = fs::symlink_metadata(&input)?;
        if !before.is_dir() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "expected a directory",
            ));
        }
        let root = Self {
            canonical: input.canonicalize()?,
            input,
            dev: before.dev(),
            ino: before.ino(),
        };
        root.verify()?;
        Ok(root)
    }

    pub fn canonical(&self) -> &Path {
        &self.canonical
    }

    pub fn identity(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }

    /// A snapshot check that both the input and the canonical path still name the enrolled
    /// directory through the same resolution and that no other volume is mounted beneath it.
    pub fn verify(&self) -> io::Result<()> {
        let changed = |what| Err(io::Error::other(format!("watch root changed: {what}")));
        for path in [&self.input, &self.canonical] {
            let meta = fs::symlink_metadata(path)?;
            if !meta.is_dir() || (meta.dev(), meta.ino()) != (self.dev, self.ino) {
                return changed("identity");
            }
        }
        if self.input.canonicalize()? != self.canonical
            || self.canonical.canonicalize()? != self.canonical
        {
            return changed("resolution");
        }
        if nested_mount(&self.canonical, &mount_points()?) {
            return changed("volume mounted beneath root");
        }
        Ok(())
    }
}

/// Mounted descendants are not allowed: returns the first mount point strictly beneath `root`.
fn nested_mount(root: &Path, mounts: &[PathBuf]) -> bool {
    const DATA: &str = "/System/Volumes/Data";
    mounts.iter().any(|mount| {
        // Data-volume mounts may be reported through the firmlinked path or under DATA.
        let firmlinked = mount
            .strip_prefix(DATA)
            .ok()
            .filter(|_| !root.starts_with(DATA))
            .map(|rest| Path::new("/").join(rest));
        [Some(mount.clone()), firmlinked]
            .into_iter()
            .flatten()
            .any(|m| m != root && m.starts_with(root))
    })
}

#[allow(unsafe_code)]
fn mount_points() -> io::Result<Vec<PathBuf>> {
    const MNT_NOWAIT: c_int = 2;
    let mut capacity = 32usize;
    loop {
        let mut buffer: Vec<StatFs> = Vec::with_capacity(capacity);
        let bytes = c_int::try_from(capacity * size_of::<StatFs>()).map_err(io::Error::other)?;
        // SAFETY: the kernel writes at most `bytes` into the reserved, properly aligned buffer.
        let count = unsafe { getfsstat(buffer.as_mut_ptr(), bytes, MNT_NOWAIT) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let count = count as usize;
        if count >= capacity {
            capacity = count * 2;
            continue;
        }
        unsafe { buffer.set_len(count) };
        return Ok(buffer
            .iter()
            .map(|fs| {
                let name = unsafe { CStr::from_ptr(fs.f_mntonname.as_ptr()) };
                PathBuf::from(std::ffi::OsStr::from_bytes(name.to_bytes()))
            })
            .collect());
    }
}

/// A single consumer. Each pass means "reconcile the whole root", never a path-level mutation.
pub struct Changes {
    mailbox: Arc<Mailbox>,
    root: Option<Arc<Root>>,
    revalidate_every: Duration,
    next_check: Instant,
}

/// An admitted reconciliation. Dropping it without an outcome counts as a retryable failure.
#[must_use]
pub struct Pass<'a> {
    changes: &'a mut Changes,
    done: bool,
}

impl Pass<'_> {
    pub fn succeeded(mut self) {
        self.done = true;
        self.changes.mailbox.finish(Ok(()));
    }

    pub fn failed(mut self, failure: Failure) {
        self.done = true;
        self.changes.mailbox.finish(Err(failure));
    }

    /// Re-check root identity, e.g. immediately before publication. Failure is terminal.
    pub fn verify_root(&self) -> Result<(), StopReason> {
        self.changes.verify_root()
    }
}

impl Drop for Pass<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.changes.mailbox.finish(Err(Failure::Retryable));
        }
    }
}

impl Changes {
    pub fn stop_reason(&self) -> Option<StopReason> {
        self.mailbox
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stopped
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.mailbox
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .failures
    }

    pub fn verify_root(&self) -> Result<(), StopReason> {
        if let Some(root) = &self.root
            && root.verify().is_err()
        {
            self.mailbox.stop(StopReason::RootInvalidated);
        }
        self.stop_reason().map_or(Ok(()), Err)
    }

    pub fn wait(&mut self) -> Result<Pass<'_>, StopReason> {
        let mut pending = self
            .mailbox
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(reason) = pending.stopped {
                return Err(reason);
            }
            let now = Instant::now();
            let mut due = pending
                .due
                .map_or(pending.backstop, |d| d.min(pending.backstop));
            if let Some(not_before) = pending.not_before {
                due = due.max(not_before);
            }
            if due <= now {
                pending.due = None;
                pending.backstop = now + self.mailbox.reconcile_every;
                break;
            }
            if self.root.is_some() && self.next_check <= now {
                drop(pending);
                self.next_check = now + self.revalidate_every;
                // Turns a failed identity check into a terminal stop.
                let _ = self.verify_root();
                pending = self
                    .mailbox
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                continue;
            }
            let until = if self.root.is_some() {
                due.min(self.next_check)
            } else {
                due
            };
            #[cfg(test)]
            {
                pending.parked += 1;
            }
            (pending, _) = self
                .mailbox
                .ready
                .wait_timeout(pending, until - now)
                .unwrap_or_else(|e| e.into_inner());
            #[cfg(test)]
            {
                pending.parked -= 1;
            }
        }
        drop(pending);
        self.next_check = Instant::now() + self.revalidate_every;
        // Never hand out a pass for a root that no longer resolves to the enrolled directory.
        self.verify_root()?;
        Ok(Pass {
            changes: self,
            done: false,
        })
    }
}

/// Owns the OS stream. Stop admission first, then tear down the native stream and join the
/// consumer outside session/publication locks. `request_stop` only revokes hints: it neither
/// cancels nor joins an owner's worker.
pub struct Watch {
    mailbox: Arc<Mailbox>,
    root: Arc<Root>,
    native: NativeStream,
}

impl Watch {
    pub fn start(root: &Path) -> io::Result<(Self, Changes)> {
        Self::start_with(root, Config::default())
    }

    pub fn start_with(root: &Path, mut config: Config) -> io::Result<(Self, Changes)> {
        let root = Arc::new(Root::enroll(root)?);
        let path = CString::new(root.canonical.as_os_str().as_bytes())?;
        let mailbox = Arc::new(Mailbox::new(&config));
        config.created(&mailbox);
        let native = NativeStream::start(&path, &mailbox, config.skip_native_start())?;
        config.started();
        // The stream is registered: anything changed from here on is either reported or seen
        // by the bootstrap scan. Prove the registered path is still the enrolled root.
        root.verify()?;
        mailbox.dirty(Instant::now());
        Ok((
            Self {
                native,
                root: root.clone(),
                mailbox: mailbox.clone(),
            },
            Changes {
                mailbox,
                root: Some(root),
                revalidate_every: config.revalidate_every,
                next_check: Instant::now() + config.revalidate_every,
            },
        ))
    }

    pub fn root(&self) -> &Root {
        &self.root
    }

    /// Revoke pending and future hints without waiting for the OS queue.
    pub fn request_stop(&self) {
        self.mailbox.stop(StopReason::Requested);
    }

    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.request_stop();
        self.native.close();
    }
}

#[repr(C)]
struct StatFs {
    f_bsize: u32,
    f_iosize: i32,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: [i32; 2],
    f_owner: u32,
    f_type: u32,
    f_flags: u32,
    f_fssubtype: u32,
    f_fstypename: [c_char; 16],
    f_mntonname: [c_char; 1024],
    f_mntfromname: [c_char; 1024],
    f_flags_ext: u32,
    f_reserved: [u32; 7],
}

// The 64-bit-inode `struct statfs` from <sys/mount.h>.
const _: () = assert!(size_of::<StatFs>() == 2168);

#[allow(unsafe_code)]
unsafe extern "C" {
    #[cfg_attr(target_arch = "x86_64", link_name = "getfsstat$INODE64")]
    fn getfsstat(buf: *mut StatFs, bufsize: c_int, mode: c_int) -> c_int;
}

struct NativeStream {
    stream: *mut c_void,
    queue: *mut c_void,
    started: bool,
}

// The owner may move threads; only the private serial queue calls back, and it sees only Mailbox.
#[allow(unsafe_code)]
unsafe impl Send for NativeStream {}

#[allow(unsafe_code)]
impl NativeStream {
    fn start(path: &CString, mailbox: &Arc<Mailbox>, skip_start: bool) -> io::Result<Self> {
        // CoreServices owns a context reference via the Arc retain/release callbacks.
        // Release all local CF refs even if stream creation or startup fails.
        unsafe {
            let string = CFStringCreateWithFileSystemRepresentation(ptr::null(), path.as_ptr());
            if string.is_null() {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "unrepresentable watch path",
                ));
            }
            let paths = CFArrayCreate(ptr::null(), &string, 1, &kCFTypeArrayCallBacks);
            if paths.is_null() {
                CFRelease(string);
                return Err(io::Error::other("failed to allocate watch path list"));
            }
            let mut context = Context {
                version: 0,
                info: Arc::as_ptr(mailbox).cast_mut().cast(),
                retain: Some(retain_mailbox),
                release: Some(release_mailbox),
                copy_description: None,
            };
            let stream = FSEventStreamCreate(
                ptr::null(),
                event_callback,
                &mut context,
                paths,
                SINCE_NOW,
                NATIVE_LATENCY_SECONDS,
                WATCH_ROOT,
            );
            CFRelease(paths);
            CFRelease(string);
            if stream.is_null() {
                return Err(io::Error::other("failed to create FSEvents stream"));
            }
            let queue = dispatch_queue_create(c"ssync.folder-watch".as_ptr(), ptr::null());
            if queue.is_null() {
                FSEventStreamRelease(stream);
                return Err(io::Error::other("failed to create FSEvents queue"));
            }
            FSEventStreamSetDispatchQueue(stream, queue);
            // `skip_start` is a test seam for a scheduled stream that fails to start.
            let native = Self {
                stream,
                queue,
                started: !skip_start && FSEventStreamStart(stream) != 0,
            };
            if !native.started {
                return Err(io::Error::other("failed to start FSEvents stream"));
            }
            Ok(native)
        }
    }

    fn close(&mut self) {
        if self.stream.is_null() {
            return;
        }
        // No user code runs on this queue, and teardown never runs from a callback.
        unsafe {
            if self.started {
                FSEventStreamStop(self.stream);
            }
            FSEventStreamInvalidate(self.stream);
            dispatch_sync_f(self.queue, ptr::null_mut(), drained);
            FSEventStreamRelease(self.stream);
            dispatch_release(self.queue);
        }
        self.stream = ptr::null_mut();
    }
}

#[allow(unsafe_code)]
impl Drop for NativeStream {
    fn drop(&mut self) {
        self.close();
    }
}

#[allow(unsafe_code)]
unsafe extern "C" fn drained(_: *mut c_void) {}

#[allow(unsafe_code)]
unsafe extern "C" fn retain_mailbox(info: *const c_void) -> *const c_void {
    unsafe { Arc::increment_strong_count(info.cast::<Mailbox>()) };
    info
}

#[allow(unsafe_code)]
unsafe extern "C" fn release_mailbox(info: *const c_void) {
    unsafe { Arc::decrement_strong_count(info.cast::<Mailbox>()) };
}

#[allow(unsafe_code)]
unsafe extern "C" fn event_callback(
    _: *const c_void,
    info: *mut c_void,
    count: usize,
    _: *mut c_void,
    flags: *const u32,
    _: *const u64,
) {
    // A panic must never unwind across the CoreServices boundary: `extern "C"` turns an
    // escaping panic into a process abort. The mailbox locks recover from poisoning, and this
    // catch is the last guard for anything else.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if count != 0 {
            // FSEvents supplies `count` flags for the duration of the callback and retains `info`.
            let (mailbox, flags) = unsafe {
                (
                    &*info.cast::<Mailbox>(),
                    std::slice::from_raw_parts(flags, count),
                )
            };
            mailbox.events(flags);
        }
    }));
}

#[repr(C)]
struct Context {
    version: isize,
    info: *mut c_void,
    retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<unsafe extern "C" fn(*const c_void)>,
    copy_description: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
}

type Callback =
    unsafe extern "C" fn(*const c_void, *mut c_void, usize, *mut c_void, *const u32, *const u64);

#[link(name = "CoreServices", kind = "framework")]
#[allow(unsafe_code)]
unsafe extern "C" {
    fn FSEventStreamCreate(
        allocator: *const c_void,
        callback: Callback,
        context: *mut Context,
        paths: *const c_void,
        since: u64,
        latency: f64,
        flags: u32,
    ) -> *mut c_void;
    fn FSEventStreamSetDispatchQueue(stream: *mut c_void, queue: *mut c_void);
    fn FSEventStreamStart(stream: *mut c_void) -> u8;
    fn FSEventStreamStop(stream: *mut c_void);
    fn FSEventStreamInvalidate(stream: *mut c_void);
    fn FSEventStreamRelease(stream: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
#[allow(unsafe_code)]
unsafe extern "C" {
    fn CFStringCreateWithFileSystemRepresentation(
        allocator: *const c_void,
        path: *const c_char,
    ) -> *const c_void;
    fn CFArrayCreate(
        allocator: *const c_void,
        values: *const *const c_void,
        count: isize,
        callbacks: *const ArrayCallbacks,
    ) -> *const c_void;
    fn CFRelease(value: *const c_void);
    static kCFTypeArrayCallBacks: ArrayCallbacks;
}

#[repr(C)]
struct ArrayCallbacks {
    version: isize,
    retain: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void>,
    release: Option<unsafe extern "C" fn(*const c_void, *const c_void)>,
    describe: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    equal: Option<unsafe extern "C" fn(*const c_void, *const c_void) -> u8>,
}

#[allow(unsafe_code)]
unsafe extern "C" {
    fn dispatch_queue_create(label: *const c_char, attributes: *const c_void) -> *mut c_void;
    fn dispatch_sync_f(
        queue: *mut c_void,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
    fn dispatch_release(queue: *mut c_void);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mailbox whose `pending` mutex was poisoned by an earlier panic while holding it.
    fn poisoned() -> Mailbox {
        let mb = Mailbox::new(&Config::default());
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mb.pending.lock().unwrap();
            panic!("poison the mailbox lock");
        }));
        mb
    }

    /// A poisoned `pending` guard must not become fatal on the FSEvents path: the lock is
    /// recovered and events are still processed.
    #[test]
    fn poisoned_pending_is_recovered_not_fatal() {
        let mb = poisoned();
        mb.dirty(Instant::now());
        assert!(
            mb.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .due
                .is_some()
        );
        mb.events(&[ROOT_CHANGED]);
        assert_eq!(
            mb.pending.lock().unwrap_or_else(|e| e.into_inner()).stopped,
            Some(StopReason::RootInvalidated)
        );
    }

    /// `event_callback` is an `extern "C"` boundary that CoreServices reaches with the mailbox:
    /// a panic here would abort the process, so a poisoned mailbox must neither panic nor abort.
    #[test]
    #[allow(unsafe_code)]
    fn event_callback_survives_poisoned_mailbox() {
        let mb = Arc::new(poisoned());
        let flags = [ROOT_CHANGED];
        unsafe {
            event_callback(
                std::ptr::null(),
                Arc::as_ptr(&mb) as *mut c_void,
                flags.len(),
                std::ptr::null_mut(),
                flags.as_ptr(),
                std::ptr::null(),
            )
        };
        assert_eq!(
            mb.pending.lock().unwrap_or_else(|e| e.into_inner()).stopped,
            Some(StopReason::RootInvalidated)
        );
    }
}
