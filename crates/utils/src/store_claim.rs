//! The guard that keeps every embedded store open at most once.
//!
//! An embedded store (a Ladybug graph file, a LanceDB directory, a Qdrant Edge
//! data directory) must have exactly one live owner. Opening it twice — two
//! engine handles in one process, or two processes — is a misconfiguration,
//! and the stores' own locks do not reliably refuse it:
//!
//! - Ladybug takes POSIX `fcntl(F_SETLK)` record locks. Those are owned by the
//!   *process*, so a second `Database` on a path this process already has open
//!   is granted the lock and opens silently. The two instances then keep
//!   separate buffer managers over one data file and one `.wal`, and whichever
//!   checkpoints last overwrites the other's view and unlinks the shared log
//!   (`crates/graph/tests/ladybug_stale_instance.rs` pins that hazard).
//! - LanceDB takes no lock at all: two adapters on one directory keep
//!   separate write paths, so a membership update one makes can be lost to the
//!   other's.
//! - Qdrant Edge takes a `flock` on each collection's WAL. That one *is* per
//!   open file description, so the second open of a collection fails — but
//!   only when the collection is first touched, as a `WouldBlock` I/O error on
//!   every search and write, never at open.
//!
//! So an adapter for such a store takes a [`StoreClaim`] on the store's root
//! in its constructor, before it opens anything, and keeps it for exactly as
//! long as it may still hold the store's files or locks. The claim is two
//! guards taken together:
//!
//! 1. **In this process**: a process-wide registry keyed by the store's
//!    canonical path ([`store_key`]). A second claim while the first is alive
//!    fails with [`StoreInUse`] ("already open in this process").
//! 2. **Across processes**: an exclusive, non-blocking OS lock
//!    ([`std::fs::File::try_lock`]) on the store's lock file, a sibling of
//!    the store named `<store>`[`LOCK_FILE_SUFFIX`] ([`lock_file_path`]). It
//!    is held exactly as long as the in-process claim, and a lock another
//!    process holds fails with [`StoreInUse`] too ("held by another
//!    process"). A lock file that exists but this process cannot write (made
//!    by another user) is opened read-only and locked all the same.
//!
//! Either refusal happens before any store file is touched, and is logged at
//! `warn` here, so every adapter reports it the same way: once, where it is
//! raised. A caller that handles a refusal as a normal outcome (a probe of a
//! store that may be open, a rebuild it parks when its own store refuses
//! it) runs the open inside [`unlogged`] or uses
//! [`StoreClaim::acquire_unlogged`], and logs a refusal it then passes on
//! with [`StoreInUse::log_refusal`].
//!
//! ## The lock file's lifetime
//!
//! Releasing a claim never deletes the lock file. Only a caller deleting the
//! store itself removes it, while it still holds the claim
//! ([`StoreClaim::remove_lock_file`]). Another process may have opened the
//! file just before that and lock it just after: it then holds a lock on a
//! file no path names, next to a new one a later opener would create and
//! lock. So after locking, an opener checks that the path still names the
//! file it locked (same device and inode), and starts over when it does not.
//! That check is Unix-only; on Windows a lock file deleted in that window can
//! let one open through.
//!
//! Where no lock file can be created at all (the store's *parent* directory
//! is read-only, or wasm), the claim falls back to the in-process guard, and
//! says so at `warn`: another process opening the store is then not refused.

//! The claim is released by dropping it, and only then. An adapter ties it to
//! the lifetime of whatever holds the files (for Ladybug the `Database`, for
//! LanceDB the connection, for Qdrant every loaded shard), so a store becomes
//! claimable again exactly when the previous owner has really let go — not
//! when a handle was merely asked to close while an in-flight query still
//! holds the files open.
//!
//! An adapter's `close()` marks its claim *releasing*
//! ([`StoreClaim::mark_releasing`]). A new open of a store whose claim is
//! releasing waits for it ([`StoreClaim::acquire_async`], bounded by
//! [`RELEASE_WAIT`]), so closing a store and opening it again works without
//! the caller retrying, even while an in-flight operation still finishes on
//! the old engine. A claim that is *not* releasing (a live engine) is refused
//! at once: a second live open is a setup error, not something to wait out.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

/// The stable machine-readable code of a [`StoreInUse`] error, as the bindings
/// report it.
pub const STORE_IN_USE_CODE: &str = "STORE_IN_USE";

/// Whether `message` carries a [`StoreInUse`] error's text. Errors raised
/// mid-operation reach the bindings flattened into another error's message
/// (`cognify failed: …`); its `Display` starts with this marker, so the
/// bindings can still report [`STORE_IN_USE_CODE`].
pub fn mentions_store_in_use(message: &str) -> bool {
    message.contains(STORE_IN_USE_MARKER)
}

/// The prefix of every [`StoreInUse`] message.
const STORE_IN_USE_MARKER: &str = "STORE_IN_USE: the ";

/// The suffix of a store's lock file: the store at `/x/graph` is locked
/// through `/x/graph.cognee-lock` (see [`lock_file_path`]).
pub const LOCK_FILE_SUFFIX: &str = ".cognee-lock";

/// How long [`StoreClaim::acquire_async`] waits for a claim that is being
/// released (its engine was closed, and an in-flight operation still holds
/// it) before it gives up with [`StoreInUse`].
pub const RELEASE_WAIT: Duration = Duration::from_secs(30);

/// How often a waiting [`StoreClaim::acquire_async`] looks again.
const RELEASE_POLL: Duration = Duration::from_millis(10);

/// How long an acquire waits for a lock file this process released but a
/// child forked meanwhile still holds until its `exec` (a fork duplicates
/// every descriptor, close-on-exec ones included, until then).
const INHERITED_LOCK_WAIT: Duration = Duration::from_secs(2);

/// [`INHERITED_LOCK_WAIT`] in polls of [`RELEASE_POLL`].
fn inherited_polls() -> u128 {
    INHERITED_LOCK_WAIT.as_millis() / RELEASE_POLL.as_millis().max(1)
}

/// A claimed store, as the registry knows it.
#[derive(Debug, Default)]
struct Claimed {
    /// Its engine was closed; the claim goes once in-flight work lets go.
    releasing: bool,
}

/// Every store currently claimed in this process, by [`store_key`].
static CLAIMED: LazyLock<Mutex<HashMap<PathBuf, Claimed>>> = LazyLock::new(Default::default);

/// Why a store could not be claimed; see [`StoreInUse::reason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InUseReason {
    /// A live engine in this process has the store open.
    OpenInThisProcess,
    /// An engine in this process was closed, but an in-flight operation still
    /// held the store when the wait for it ran out.
    StillReleasing,
    /// Another process holds the store's lock file.
    HeldByAnotherProcess,
}

/// An open of an embedded store that this process, or another one, already
/// has open; see the [module docs](self).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreInUse(Box<InUse>);

/// What a [`StoreInUse`] reports; boxed, so the error enums that carry one
/// stay small.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InUse {
    /// The store's [`store_key`], for comparisons.
    path: PathBuf,
    /// The store's canonical path as spelled on disk, for messages.
    on_disk: PathBuf,
    store: &'static str,
    reason: InUseReason,
    /// The holder's process id, when its lock file names it.
    holder_pid: Option<u32>,
    /// How long the open waited for a releasing claim, when it did.
    waited: Option<Duration>,
}

impl StoreInUse {
    /// The store's [`store_key`]: its canonical path, case-folded on a
    /// case-insensitive filesystem. Compare it with [`store_key`],
    /// [`StoreClaim::path`] or an adapter's `store_paths()`; for showing the
    /// store, use [`on_disk_path`](Self::on_disk_path) (as `Display` does).
    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// The store's canonical path as spelled on disk (not case-folded).
    pub fn on_disk_path(&self) -> &Path {
        &self.0.on_disk
    }

    /// What kind of store it is (`"ladybug graph"`, `"qdrant vector"`, ...).
    pub fn store(&self) -> &'static str {
        self.0.store
    }

    /// Why the store could not be claimed.
    pub fn reason(&self) -> InUseReason {
        self.0.reason
    }

    /// Log this refusal at `warn`, as an acquire logs every refusal it
    /// returns. For a caller that acquired [`unlogged`] and passes the
    /// refusal on as final: it then appears in the log exactly once.
    pub fn log_refusal(&self) {
        tracing::warn!(
            store = self.0.store,
            path = %self.0.on_disk.display(),
            reason = ?self.0.reason,
            "refused a second open of an embedded store: {self}"
        );
    }
}

impl fmt::Display for StoreInUse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{STORE_IN_USE_CODE}: the {} store at {} ",
            self.0.store,
            self.0.on_disk.display()
        )?;
        match self.0.reason {
            InUseReason::OpenInThisProcess => write!(
                f,
                "is already open in this process; use one handle per store (close the \
                 engine that holds it, and let its in-flight operations finish, before \
                 opening it again)"
            ),
            InUseReason::StillReleasing => {
                write!(
                    f,
                    "is already open in this process: it was closed, but an operation still \
                     holds it"
                )?;
                if let Some(waited) = self.0.waited {
                    write!(f, " after a wait of {waited:?}")?;
                }
                write!(
                    f,
                    "; let its in-flight operations finish before opening it again"
                )
            }
            // The lock names this process, yet no claim of it holds the
            // store (see `Refused::Inherited`).
            InUseReason::HeldByAnotherProcess if self.0.holder_pid == Some(std::process::id()) => {
                write!(
                    f,
                    "is locked under this process's id (pid {}), but no handle of this \
                     process holds it: a child process forked from this one still has the \
                     lock (until it execs or exits), a second copy of this library in this \
                     process holds it, or a process in another PID namespace (container) \
                     with the same pid does; close it there first (lock file {})",
                    std::process::id(),
                    lock_file_path(&self.0.on_disk).display()
                )
            }
            InUseReason::HeldByAnotherProcess => {
                write!(f, "is held by another process")?;
                if let Some(pid) = self.0.holder_pid {
                    write!(f, " (pid {pid})")?;
                }
                write!(
                    f,
                    "; use one process per store, or close it there first (lock file {})",
                    lock_file_path(&self.0.on_disk).display()
                )
            }
        }
    }
}

impl std::error::Error for StoreInUse {}

/// Proof that this process owns an embedded store; see the [module docs](self).
///
/// Dropping it releases the store: the OS lock first, then the in-process
/// entry, so the next claim finds both free.
#[derive(Debug)]
#[must_use = "the store is released as soon as the claim is dropped"]
pub struct StoreClaim {
    key: PathBuf,
    /// The store's canonical path, as spelled on disk (not case-folded).
    canonical: PathBuf,
    /// The open, exclusively locked lock file; `None` where no OS lock could
    /// be taken (wasm, a read-only or otherwise unwritable parent directory —
    /// logged when it happens).
    lock: Option<std::fs::File>,
}

impl StoreClaim {
    /// Claim the store rooted at `path`, without waiting.
    ///
    /// `path` need not exist yet (a store created on first open); it is keyed
    /// by its canonical form, so two spellings of one path (relative and
    /// absolute, through a symlinked parent) are the same store. Its parent
    /// directory is created if missing, for the lock file. It does not see a
    /// hard link to the same file, a second copy of this crate's statics in
    /// one process, or code that opens the store without claiming it (lbug
    /// used directly).
    ///
    /// A claim that is being released counts as held here; async callers use
    /// [`acquire_async`](Self::acquire_async), which waits for it.
    ///
    /// # Errors
    /// [`StoreInUse`] while another claim on the same store is alive in this
    /// process, or another process holds the store's lock file. Logged at
    /// `warn`, unless called inside [`unlogged`].
    pub fn acquire(path: &Path, store: &'static str) -> Result<Self, StoreInUse> {
        let mut waited = 0u128;
        loop {
            match Self::try_acquire(path, store) {
                Err(Refused::Inherited(_)) if waited < inherited_polls() => {
                    waited += 1;
                    std::thread::sleep(RELEASE_POLL);
                }
                other => return other.map_err(Refused::finish),
            }
        }
    }

    /// [`acquire`](Self::acquire) without logging a refusal, for a caller
    /// that handles one as a normal outcome (a probe of a store this process
    /// may have open). A refusal it passes on as final it logs itself
    /// ([`StoreInUse::log_refusal`]).
    ///
    /// # Errors
    /// As [`acquire`](Self::acquire), unlogged.
    pub fn acquire_unlogged(path: &Path, store: &'static str) -> Result<Self, StoreInUse> {
        let _scope = UnloggedScope::enter();
        Self::acquire(path, store)
    }

    /// [`acquire`](Self::acquire), but a claim this process is releasing
    /// (its engine was closed while an in-flight operation still held it) is
    /// waited for, up to [`RELEASE_WAIT`]. A live claim, or another
    /// process's lock, is refused at once. The wait sleeps on a timer, never
    /// blocking an async runtime worker.
    ///
    /// # Errors
    /// As [`acquire`](Self::acquire); [`InUseReason::StillReleasing`] when
    /// the wait runs out.
    pub async fn acquire_async(path: &Path, store: &'static str) -> Result<Self, StoreInUse> {
        Self::acquire_async_within(path, store, RELEASE_WAIT).await
    }

    /// [`acquire_async`](Self::acquire_async) with an explicit bound on the
    /// wait (for tests).
    pub(crate) async fn acquire_async_within(
        path: &Path,
        store: &'static str,
        wait: Duration,
    ) -> Result<Self, StoreInUse> {
        // A count of polls, not a deadline: `Instant::now` panics on wasm.
        let polls = wait.as_millis() / RELEASE_POLL.as_millis().max(1);
        let mut waited = 0u128;
        let mut inherited = 0u128;
        loop {
            match Self::try_acquire(path, store) {
                Err(Refused::Inherited(_)) if inherited < inherited_polls() => {
                    inherited += 1;
                    futures_timer::Delay::new(RELEASE_POLL).await;
                }
                Err(Refused::Releasing(in_use)) if waited < polls => {
                    if waited == 0 {
                        tracing::info!(
                            store,
                            path = %in_use.0.on_disk.display(),
                            "waiting for the store's previous engine to finish releasing it"
                        );
                    }
                    waited += 1;
                    futures_timer::Delay::new(RELEASE_POLL).await;
                }
                Err(Refused::Releasing(mut in_use)) => {
                    in_use.0.waited = (waited > 0).then_some(wait);
                    return Err(Refused::Releasing(in_use).finish());
                }
                other => return other.map_err(Refused::finish),
            }
        }
    }

    fn try_acquire(path: &Path, store: &'static str) -> Result<Self, Refused> {
        let (canonical, key) = canonical_and_key(path, is_case_insensitive);
        let mut claimed = CLAIMED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = claimed.get(&key) {
            let in_use = |reason| {
                StoreInUse(Box::new(InUse {
                    path: key.clone(),
                    on_disk: canonical.clone(),
                    store,
                    reason,
                    holder_pid: None,
                    waited: None,
                }))
            };
            return Err(if entry.releasing {
                Refused::Releasing(in_use(InUseReason::StillReleasing))
            } else {
                Refused::Live(in_use(InUseReason::OpenInThisProcess))
            });
        }
        let lock = match lock_exclusively(&lock_file_path(&canonical)) {
            Ok(file) => Some(file),
            Err(LockFailure::Held { holder_pid }) => {
                let in_use = StoreInUse(Box::new(InUse {
                    path: key,
                    on_disk: canonical,
                    store,
                    reason: InUseReason::HeldByAnotherProcess,
                    holder_pid,
                    waited: None,
                }));
                // The registry has no entry, so no claim of this process
                // holds it: a lock naming this process is a released claim's
                // descriptor a forked child still has (see `Inherited`).
                return Err(if holder_pid == Some(std::process::id()) {
                    Refused::Inherited(in_use)
                } else {
                    Refused::Live(in_use)
                });
            }
            Err(LockFailure::Unsupported) => None,
            Err(LockFailure::Io(error)) => {
                tracing::warn!(
                    store,
                    path = %canonical.display(),
                    %error,
                    "could not lock the store's lock file; another process opening this \
                     store will not be refused"
                );
                None
            }
        };
        claimed.insert(key.clone(), Claimed::default());
        Ok(Self {
            key,
            canonical,
            lock,
        })
    }

    /// The store this claim holds, as its [`store_key`] (case-folded on a
    /// case-insensitive filesystem).
    pub fn path(&self) -> &Path {
        &self.key
    }

    /// The lock file this claim holds (see [`lock_file_path`]).
    pub fn lock_path(&self) -> PathBuf {
        lock_file_path(&self.canonical)
    }

    /// Mark this claim as being released: its engine was closed, and the
    /// claim goes when the last in-flight operation drops it. A new open of
    /// the store then waits for it ([`acquire_async`](Self::acquire_async))
    /// instead of failing at once. Idempotent.
    pub fn mark_releasing(&self) {
        if let Some(entry) = CLAIMED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(&self.key)
        {
            entry.releasing = true;
        }
    }

    /// Remove the store's lock file, for a caller that is deleting the store
    /// itself (its files are gone, or about to go, under this claim). Holding
    /// the claim, nobody else can have the store open. A missing file is not
    /// an error.
    ///
    /// # Errors
    /// The I/O error of the removal.
    pub fn remove_lock_file(&self) -> std::io::Result<()> {
        match std::fs::remove_file(self.lock_path()) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

impl Drop for StoreClaim {
    fn drop(&mut self) {
        // Never panic here: a claim is often dropped while unwinding.
        let mut claimed = CLAIMED.lock().unwrap_or_else(PoisonError::into_inner);
        // The OS lock goes with the descriptor, before the entry, so whoever
        // the entry lets in next can take it.
        drop(self.lock.take());
        claimed.remove(&self.key);
    }
}

/// A failed [`StoreClaim::try_acquire`]: a claim that is releasing can be
/// waited for, anything else cannot.
enum Refused {
    Releasing(StoreInUse),
    /// The lock file is locked, but it names this process: a descriptor of
    /// a claim this process just released, still held for a moment by a
    /// child forked in between (it closes on the child's `exec`). Waited for
    /// briefly, [`INHERITED_LOCK_WAIT`].
    Inherited(StoreInUse),
    Live(StoreInUse),
}

impl Refused {
    /// The error where the refusal is final: logged, unless inside
    /// [`unlogged`].
    fn finish(self) -> StoreInUse {
        let in_use = match self {
            Refused::Releasing(in_use) | Refused::Inherited(in_use) | Refused::Live(in_use) => {
                in_use
            }
        };
        if !UnloggedScope::active() {
            in_use.log_refusal();
        }
        in_use
    }
}

thread_local! {
    /// How many [`UnloggedScope`]s are open on this thread.
    static UNLOGGED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// While alive, refusals raised on this thread are not logged.
struct UnloggedScope;

impl UnloggedScope {
    fn enter() -> Self {
        UNLOGGED.with(|depth| depth.set(depth.get().saturating_add(1)));
        Self
    }

    fn active() -> bool {
        UNLOGGED.with(|depth| depth.get() > 0)
    }
}

impl Drop for UnloggedScope {
    fn drop(&mut self) {
        UNLOGGED.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// Run `future` with every store refusal it raises left unlogged: for a
/// caller that handles a [`StoreInUse`] from it as a normal outcome (the
/// component manager parks a rebuild its own open store refuses), and logs
/// one it passes on as final itself ([`StoreInUse::log_refusal`]), so each
/// refusal that reaches a user is logged exactly once.
///
/// It covers the code `future` polls, on whatever thread polls it; not work
/// that `future` spawns onto other tasks or threads, which logs as usual.
pub async fn unlogged<F: std::future::Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| {
        let _scope = UnloggedScope::enter();
        future.as_mut().poll(cx)
    })
    .await
}

/// The lock file of the store at `path`: a sibling named
/// `<path>`[`LOCK_FILE_SUFFIX`], so it works the same for a store that is a
/// file (Ladybug) and one that is a directory (LanceDB, Qdrant), and a
/// directory store can be removed whole without touching it. A caller that
/// deletes a store removes it as well.
pub fn lock_file_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(LOCK_FILE_SUFFIX);
    PathBuf::from(name)
}

/// The local path of a store location, when it names one: a plain path, or
/// a `file://` URI (`file:///x`, `file://localhost/x`; percent-escapes
/// decoded). `None` for a location that is not on this machine's disk: empty,
/// `:memory:`, `memory://...`, an object store (`s3://`, `gs://`, `az://`,
/// ...) or a `file://` URI naming another host.
///
/// The one test of "is this store local" for everything that must agree on
/// it: the adapter that claims the store, the delete that claims it to
/// remove it, and the fingerprint that keys it.
pub fn local_store_path(location: &str) -> Option<PathBuf> {
    if location.is_empty() || location == ":memory:" {
        return None;
    }
    let Some((scheme, rest)) = location.split_once("://") else {
        return Some(PathBuf::from(location));
    };
    let is_scheme = scheme
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !is_scheme {
        // `://` inside a path, not after a scheme.
        return Some(PathBuf::from(location));
    }
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    if !path.starts_with('/') {
        // `file://host/...`: another machine's file.
        return None;
    }
    let path = percent_decode(path);
    // `file:///C:/x` names `C:/x` on Windows.
    if cfg!(windows) {
        let bytes = path.as_bytes();
        if bytes.len() >= 3 && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
            return Some(PathBuf::from(&path[1..]));
        }
    }
    Some(PathBuf::from(path))
}

/// `%XX` escapes decoded; anything else (a stray `%`, a result that is not
/// UTF-8) kept as written.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| char::from(b).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(&hi), Some(&lo)) = (bytes.get(i + 1), bytes.get(i + 2))
            && let (Some(hi), Some(lo)) = (hex(hi), hex(lo))
        {
            out.push(u8::try_from(hi * 16 + lo).unwrap_or(b'%'));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

#[allow(dead_code, reason = "each target constructs only some of the variants")]
enum LockFailure {
    /// Another open file description holds the lock: another process.
    Held {
        holder_pid: Option<u32>,
    },
    /// No file locks on this target (wasm).
    Unsupported,
    Io(std::io::Error),
}

/// How often [`lock_exclusively`] starts over when the lock file it locked
/// was deleted or replaced meanwhile, before it gives up.
#[cfg(not(target_arch = "wasm32"))]
const LOCK_ATTEMPTS: usize = 16;

/// Open (creating it and its parent directory if needed) and exclusively
/// lock the lock file at `lock_path`, without blocking; then write this
/// process's id into it, for the refusal another process reports.
///
/// A file that was deleted or replaced between the open and the lock (a
/// store being deleted under its claim, [`StoreClaim::remove_lock_file`]) is
/// not the store's lock any more: then it starts over with the file the path
/// names now (see the [module docs](self)).
#[cfg(not(target_arch = "wasm32"))]
fn lock_exclusively(lock_path: &Path) -> Result<std::fs::File, LockFailure> {
    use std::io::{Read, Seek, Write};

    if let Some(parent) = lock_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(LockFailure::Io)?;
    }
    for _ in 0..LOCK_ATTEMPTS {
        let mut file = open_lock_file(lock_path).map_err(LockFailure::Io)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                let mut text = String::new();
                let holder_pid = file
                    .read_to_string(&mut text)
                    .ok()
                    .and_then(|_| text.trim().parse().ok());
                return Err(LockFailure::Held { holder_pid });
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(LockFailure::Io(error)),
        }
        if !names_file(lock_path, &file) {
            continue;
        }
        // Best effort: the pid only makes another process's refusal clearer
        // (and cannot be written through a read-only descriptor).
        let _ = file
            .set_len(0)
            .and_then(|()| file.rewind())
            .and_then(|()| write!(file, "{}", std::process::id()))
            .and_then(|()| file.flush());
        return Ok(file);
    }
    Err(LockFailure::Io(std::io::Error::other(format!(
        "the lock file {} was replaced every time it was locked",
        lock_path.display()
    ))))
}

/// Open the lock file read-write, creating it; an existing one this process
/// may not write (another user's) read-only, which locks all the same.
#[cfg(not(target_arch = "wasm32"))]
fn open_lock_file(lock_path: &Path) -> std::io::Result<std::fs::File> {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
    {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            std::fs::OpenOptions::new()
                .read(true)
                .open(lock_path)
                .map_err(|_| error)
        }
        other => other,
    }
}

/// Whether `path` still names the open `file` (same device and inode).
#[cfg(unix)]
fn names_file(path: &Path, file: &std::fs::File) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
        _ => false,
    }
}

/// Not checked off Unix (see the [module docs](self)).
#[cfg(all(not(unix), not(target_arch = "wasm32")))]
fn names_file(_path: &Path, _file: &std::fs::File) -> bool {
    true
}

#[cfg(target_arch = "wasm32")]
fn lock_exclusively(_lock_path: &Path) -> Result<std::fs::File, LockFailure> {
    Err(LockFailure::Unsupported)
}

/// The registry key of a store root, so that every spelling of one store gets
/// one key, whether or not it exists yet:
///
/// - its nearest existing ancestor is canonicalized (symlinks resolved — a
///   root under Android's `/data/user/0` -> `/data/data`, or macOS `/var`,
///   keys the same before and after it is created);
/// - the components that do not exist yet are resolved lexically (`.`
///   dropped, `..` applied), since there is no file to resolve them against;
/// - on a case-insensitive filesystem (macOS APFS by default, Android shared
///   storage) the whole key is lower-cased, since `Graph` and `graph` are one
///   file there.
///
/// Public so that an adapter, or a test, can compare a path with a claim's
/// [`StoreClaim::path`] or a refusal's [`StoreInUse::path`].
pub fn store_key(path: &Path) -> PathBuf {
    canonical_and_key(path, is_case_insensitive).1
}

/// [`store_key`] with the case-sensitivity probe injected (for tests).
#[cfg(test)]
fn store_key_with(path: &Path, case_insensitive: impl Fn(&Path) -> bool) -> PathBuf {
    canonical_and_key(path, case_insensitive).1
}

/// The canonical path of `path` as spelled on disk, and its [`store_key`].
fn canonical_and_key(path: &Path, case_insensitive: impl Fn(&Path) -> bool) -> (PathBuf, PathBuf) {
    use std::path::Component;

    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let components: Vec<Component<'_>> = absolute.components().collect();
    // The longest prefix that exists, canonicalized.
    let (mut key, rest) = (0..=components.len())
        .rev()
        .find_map(|n| {
            let prefix: PathBuf = components[..n].iter().collect();
            if n == 0 {
                return None;
            }
            prefix
                .canonicalize()
                .ok()
                .map(|canonical| (canonical, &components[n..]))
        })
        .unwrap_or_else(|| (PathBuf::new(), &components[..]));
    let base_exists = !key.as_os_str().is_empty();
    let insensitive = base_exists && case_insensitive(&key);
    for component in rest {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                key.pop();
            }
            other => key.push(other.as_os_str()),
        }
    }
    if insensitive {
        let folded = PathBuf::from(key.to_string_lossy().to_lowercase());
        (key, folded)
    } else {
        (key.clone(), key)
    }
}

/// Whether the filesystem holding the existing directory `dir` ignores case:
/// some component of `dir` with a cased letter is looked up under the other
/// case and found to be the same file. `false` when it cannot tell.
fn is_case_insensitive(dir: &Path) -> bool {
    let mut probe = dir.to_path_buf();
    loop {
        if let Some(name) = probe.file_name().and_then(|n| n.to_str()) {
            let swapped: String = name
                .chars()
                .map(|c| {
                    if c.is_lowercase() {
                        c.to_uppercase().next().unwrap_or(c)
                    } else {
                        c.to_lowercase().next().unwrap_or(c)
                    }
                })
                .collect();
            if swapped != name {
                let alternate = probe.with_file_name(&swapped);
                return same_file(&probe, &alternate);
            }
        }
        if !probe.pop() {
            return false;
        }
    }
}

#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    #[test]
    fn a_second_claim_on_one_store_is_refused_until_the_first_drops() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let first = StoreClaim::acquire(&store, "test").unwrap();
        let err = StoreClaim::acquire(&store, "test").unwrap_err();
        assert_eq!(err.reason(), InUseReason::OpenInThisProcess);
        assert!(
            err.to_string().contains("already open in this process"),
            "{err}"
        );
        assert_eq!(err.path(), first.path());
        assert_eq!(err.store(), "test");
        assert!(err.to_string().starts_with(STORE_IN_USE_CODE), "{err}");
        // Shown as spelled on disk; keyed as `store_key` folds it.
        assert!(
            err.to_string().contains(&store.display().to_string()),
            "{err}"
        );
        assert_eq!(store_key(err.on_disk_path()), err.path());
        drop(first);
        let _again = StoreClaim::acquire(&store, "test").unwrap();
    }

    #[test]
    fn different_stores_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let _a = StoreClaim::acquire(&dir.path().join("a"), "test").unwrap();
        let _b = StoreClaim::acquire(&dir.path().join("b"), "test").unwrap();
    }

    /// A root whose missing part sits under a symlinked ancestor (Android's
    /// `/data/user/0` -> `/data/data` on a fresh install, macOS `/var`): the
    /// key must resolve the symlink before the store exists, or a later claim
    /// through the resolved path gets a different key and is let in.
    #[cfg(unix)]
    #[test]
    fn a_missing_root_under_a_symlinked_ancestor_keys_like_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let _first = StoreClaim::acquire(&link.join("files").join("graph"), "test").unwrap();
        std::fs::create_dir_all(real.join("files")).unwrap();
        std::fs::write(real.join("files").join("graph"), b"").unwrap();
        assert!(
            StoreClaim::acquire(&real.join("files").join("graph"), "test").is_err(),
            "the same store through its resolved path must be refused"
        );
    }

    /// `..` and `.` in the part that does not exist yet resolve lexically:
    /// two spellings of one future store are one key.
    #[test]
    fn dot_components_in_a_missing_part_are_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("stores").join("graph");
        let dotted = dir
            .path()
            .join("stores")
            .join("tmp")
            .join("..")
            .join(".")
            .join("graph");
        assert_eq!(store_key(&plain), store_key(&dotted));
        let _first = StoreClaim::acquire(&plain, "test").unwrap();
        assert!(StoreClaim::acquire(&dotted, "test").is_err());
    }

    /// On a case-insensitive filesystem two case spellings are one store.
    #[test]
    fn case_spellings_are_one_key_on_a_case_insensitive_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let lower = dir.path().join("stores").join("graph");
        let upper = dir.path().join("Stores").join("GRAPH");
        let insensitive = |_: &Path| true;
        assert_eq!(
            store_key_with(&lower, insensitive),
            store_key_with(&upper, insensitive)
        );
        // ...and two stores where case matters (this test's own filesystem,
        // as the probe reports it).
        if !is_case_insensitive(dir.path()) {
            assert_ne!(store_key(&lower), store_key(&upper));
        }
    }

    #[test]
    fn a_store_created_after_the_claim_keeps_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let _first = StoreClaim::acquire(&root, "test").unwrap();
        std::fs::create_dir(&root).unwrap();
        let spelled_differently = dir.path().join(".").join("store");
        assert!(StoreClaim::acquire(&spelled_differently, "test").is_err());
    }

    /// The claim locks `<store>.cognee-lock`, writes this process's id into
    /// it, keeps the file on release, and a lock held through another open
    /// file description (as another process would hold it) refuses the claim
    /// before anything else happens.
    #[test]
    fn the_lock_file_refuses_a_holder_outside_the_registry() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("nested").join("store");
        let lock_path = lock_file_path(&store);
        assert_eq!(
            lock_path,
            dir.path().join("nested").join("store.cognee-lock")
        );

        let claim = StoreClaim::acquire(&store, "test").unwrap();
        assert_eq!(
            std::fs::read_to_string(&lock_path).unwrap(),
            std::process::id().to_string()
        );
        assert!(
            !store.exists(),
            "the claim creates the lock file, never the store"
        );
        drop(claim);
        assert!(lock_path.exists(), "the lock file is kept on release");

        // Another holder of the OS lock, outside the in-process registry, as
        // another process (pid 1 here) holds it.
        let mut other = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        other.lock().unwrap();
        other.set_len(0).unwrap();
        std::io::Write::write_all(&mut other, b"1").unwrap();
        let err = StoreClaim::acquire(&store, "test").unwrap_err();
        assert_eq!(err.reason(), InUseReason::HeldByAnotherProcess);
        let message = err.to_string();
        assert!(message.starts_with(STORE_IN_USE_CODE), "{message}");
        assert!(message.contains("held by another process"), "{message}");
        // Windows locks are mandatory: the holder's pid cannot be read
        // through another handle while it holds the lock.
        if cfg!(unix) {
            assert!(
                message.contains("(pid 1)"),
                "the holder's pid is named: {message}"
            );
        }
        other.unlock().unwrap();
        drop(other);

        let claim = StoreClaim::acquire(&store, "test").unwrap();
        claim.remove_lock_file().unwrap();
        assert!(!lock_path.exists());
        drop(claim);
    }

    /// A lock file that still names this process, held for a moment through
    /// a descriptor of a released claim (a child forked meanwhile has it
    /// until its `exec`), is waited for, not reported as another process.
    /// Unix only: a fork's inherited descriptor is a Unix hazard, and a
    /// Windows lock hides the pid it names.
    #[cfg(unix)]
    #[test]
    fn a_released_lock_a_forked_child_still_holds_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        drop(StoreClaim::acquire(&store, "test").unwrap());
        // As the child's duplicate of the released descriptor.
        let inherited = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock_file_path(&store))
            .unwrap();
        inherited.lock().unwrap();
        let execs = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(inherited);
        });
        let claim = StoreClaim::acquire(&store, "test").expect("waited out");
        execs.join().unwrap();
        drop(claim);
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// A live claim is refused at once, even by the waiting acquire: a
    /// second live open is a setup error, not something to wait out.
    #[test]
    fn a_live_claim_is_refused_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let _first = StoreClaim::acquire(&store, "test").unwrap();
        let started = std::time::Instant::now();
        let err = block_on(StoreClaim::acquire_async(&store, "test")).unwrap_err();
        assert_eq!(err.reason(), InUseReason::OpenInThisProcess);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "refused immediately, not after the release wait"
        );
    }

    /// A claim marked releasing is waited for: the waiting acquire gets the
    /// store once the old claim drops, while the immediate one refuses.
    #[test]
    fn a_releasing_claim_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let first = StoreClaim::acquire(&store, "test").unwrap();
        first.mark_releasing();
        assert_eq!(
            StoreClaim::acquire(&store, "test").unwrap_err().reason(),
            InUseReason::StillReleasing
        );
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(first);
        });
        let second = block_on(StoreClaim::acquire_async(&store, "test"))
            .expect("the store is claimed once the releasing claim drops");
        releaser.join().unwrap();
        drop(second);
    }

    /// A release that does not finish within the bound fails, naming why.
    #[test]
    fn a_release_that_never_finishes_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let first = StoreClaim::acquire(&store, "test").unwrap();
        first.mark_releasing();
        let err = block_on(StoreClaim::acquire_async_within(
            &store,
            "test",
            Duration::from_millis(50),
        ))
        .unwrap_err();
        assert_eq!(err.reason(), InUseReason::StillReleasing);
        assert!(err.to_string().contains("was closed"), "{err}");
        assert!(
            err.to_string().contains("after a wait of 50ms"),
            "the wait that ran out is named: {err}"
        );
        // The immediate acquire waited for nothing, and says no number.
        let err = StoreClaim::acquire(&store, "test").unwrap_err();
        assert_eq!(err.reason(), InUseReason::StillReleasing);
        assert!(!err.to_string().contains("wait of"), "{err}");
        drop(first);
    }

    /// Inside [`unlogged`] (across its awaits) and [`StoreClaim::acquire_unlogged`],
    /// refusals are not logged; outside them they are. (What reaches the log
    /// is checked in child processes, `ladybug_store_in_use` /
    /// `lancedb_store_claim`, which own a global subscriber.)
    #[test]
    fn unlogged_scopes_cover_their_future_and_end_with_it() {
        assert!(!UnloggedScope::active());
        block_on(unlogged(async {
            assert!(UnloggedScope::active());
            futures_timer::Delay::new(Duration::from_millis(1)).await;
            assert!(UnloggedScope::active(), "still unlogged after an await");
        }));
        assert!(!UnloggedScope::active());

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let _first = StoreClaim::acquire(&store, "test").unwrap();
        let err = StoreClaim::acquire_unlogged(&store, "test").unwrap_err();
        assert_eq!(err.reason(), InUseReason::OpenInThisProcess);
        assert!(
            !UnloggedScope::active(),
            "the sync scope ends with the call"
        );
    }

    fn refusal(path: &str, on_disk: &str, holder_pid: Option<u32>) -> StoreInUse {
        StoreInUse(Box::new(InUse {
            path: PathBuf::from(path),
            on_disk: PathBuf::from(on_disk),
            store: "test",
            reason: InUseReason::HeldByAnotherProcess,
            holder_pid,
            waited: None,
        }))
    }

    /// The message shows the store as spelled on disk, its lock file too;
    /// `path()` stays the (case-folded) key for comparisons.
    #[test]
    fn a_refusal_shows_the_on_disk_spelling_and_keeps_the_key() {
        let in_use = refusal("/data/graph", "/Data/Graph", Some(1));
        let message = in_use.to_string();
        assert!(message.contains("store at /Data/Graph "), "{message}");
        assert!(message.contains("/Data/Graph.cognee-lock"), "{message}");
        assert!(!message.contains("/data/graph"), "{message}");
        assert_eq!(in_use.path(), Path::new("/data/graph"));
        assert_eq!(in_use.on_disk_path(), Path::new("/Data/Graph"));
    }

    /// A lock that names this process, when no claim of it holds the store,
    /// is not reported as "another process (pid <ours>)".
    #[test]
    fn a_lock_naming_this_process_is_not_blamed_on_another_process() {
        let message = refusal("/x", "/x", Some(std::process::id())).to_string();
        assert!(!message.contains("held by another process"), "{message}");
        assert!(message.contains("forked from this one"), "{message}");
        assert!(message.contains("second copy of this library"), "{message}");
        let message = refusal("/x", "/x", Some(1)).to_string();
        assert!(
            message.contains("held by another process (pid 1)"),
            "{message}"
        );
    }

    /// A lock file this process may not write (another user made it) is
    /// opened read-only and locked all the same: the cross-process guard
    /// holds. (As root the read-write open succeeds anyway.)
    #[cfg(unix)]
    #[test]
    fn a_read_only_lock_file_still_locks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let lock_path = lock_file_path(&store);
        std::fs::write(&lock_path, b"").unwrap();
        std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o444)).unwrap();

        let claim = StoreClaim::acquire(&store, "test").unwrap();
        let other = std::fs::File::open(&lock_path).unwrap();
        assert!(
            matches!(other.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            "the claim holds the OS lock through its read-only descriptor"
        );
        drop(claim);
        other.try_lock().expect("released with the claim");
    }

    /// The re-check after locking: a lock file deleted, or replaced, since
    /// it was opened is not the one its path names any more.
    #[cfg(unix)]
    #[test]
    fn a_deleted_or_replaced_lock_file_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("store.cognee-lock");
        let file = open_lock_file(&lock_path).unwrap();
        assert!(names_file(&lock_path, &file));
        std::fs::remove_file(&lock_path).unwrap();
        assert!(!names_file(&lock_path, &file), "deleted");
        std::fs::write(&lock_path, b"").unwrap();
        assert!(!names_file(&lock_path, &file), "replaced by a new file");
        // And a claim made now locks the new file.
        drop(file);
        let claim = StoreClaim::acquire(&dir.path().join("store"), "test").unwrap();
        let other = std::fs::File::open(&lock_path).unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(claim);
    }

    #[test]
    fn local_store_paths() {
        for (location, expected) in [
            ("", None),
            (":memory:", None),
            ("memory://claims", None),
            ("s3://bucket/store", None),
            ("gs://bucket/store", None),
            ("az://container/store", None),
            ("file://otherhost/data/store", None),
            ("/data/store.lance", Some("/data/store.lance")),
            ("relative/store", Some("relative/store")),
            ("/data/a://b", Some("/data/a://b")),
        ] {
            assert_eq!(
                local_store_path(location),
                expected.map(PathBuf::from),
                "{location}"
            );
        }
        if cfg!(unix) {
            for (location, expected) in [
                ("file:///data/store.lance", "/data/store.lance"),
                ("FILE:///data/store", "/data/store"),
                ("file://localhost/data/store", "/data/store"),
                ("file:///data/my%20store", "/data/my store"),
                ("file:///data/100%", "/data/100%"),
            ] {
                assert_eq!(
                    local_store_path(location),
                    Some(PathBuf::from(expected)),
                    "{location}"
                );
            }
        }
    }
}
