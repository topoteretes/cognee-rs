//! Identity-layer helpers for `send_telemetry`.
//!
//! Three layers, each used as a key in the proxy payload:
//!
//! - [`get_anonymous_id`]: project-local uuid4, file-backed at
//!   `<project_root>/.anon_id`. Honours the
//!   [`TelemetryConfig::tracking_id`](crate::TelemetryConfig::tracking_id)
//!   override (`TRACKING_ID`).
//! - [`get_persistent_id`]: machine-local uuid4, file-backed at
//!   `~/.cognee/.persistent_id`. Survives `forget(everything=True)`.
//! - [`get_api_key_tracking_id`]: deterministic PBKDF2-HMAC-SHA256
//!   hash of the LLM API key registered with [`set_llm_api_key`] (the
//!   resolved `llm.api_key` of the most recently configured handle), with
//!   a configurable salt. Stable across machines for the same key.

use std::collections::BTreeMap;
use std::sync::Mutex;

#[cfg(feature = "telemetry")]
mod inner {
    use hmac::Hmac;
    use once_cell::sync::Lazy;
    use pbkdf2::pbkdf2;
    use sha2::Sha256;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use uuid::Uuid;

    const DEFAULT_SALT: &[u8] = b"cognee.telemetry.api-key-tracking.v1";
    const ITERATIONS: u32 = 100_000;
    const DKLEN: usize = 16;

    /// Cached anonymous id. Set on first call; re-reading the file on
    /// every event would be cheap but pointless — the file content is
    /// process-stable.
    static ANON_ID: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));

    /// Cached persistent id. Same caching rationale as above.
    static PERSISTENT_ID: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));

    /// Cache-busting helper for tests. Not exposed outside the crate,
    /// and only intended for the `ids_tests` module — production code
    /// has no reason to drop these caches.
    #[cfg(test)]
    #[allow(
        clippy::unwrap_used,
        reason = "Mutex lock poison is unrecoverable — no meaningful recovery possible"
    )]
    pub(crate) fn reset_caches_for_test() {
        // lock poison is unrecoverable
        *ANON_ID.lock().unwrap() = None;
        // lock poison is unrecoverable
        *PERSISTENT_ID.lock().unwrap() = None;
    }

    /// Wipe the cached anonymous and persistent IDs so the next call
    /// re-reads from disk. Test-only: gated by
    /// `cfg(any(test, debug_assertions))` so it stays out of release
    /// builds. Integration tests in `crates/telemetry/tests/` need this
    /// because the `pub(crate)` helper above is not visible to them.
    #[cfg(any(test, debug_assertions))]
    #[doc(hidden)]
    #[allow(
        clippy::unwrap_used,
        reason = "Mutex lock poison is unrecoverable — no meaningful recovery possible"
    )]
    pub fn __test_only_reset_caches() {
        // lock poison is unrecoverable
        *ANON_ID.lock().unwrap() = None;
        // lock poison is unrecoverable
        *PERSISTENT_ID.lock().unwrap() = None;
    }

    /// Project-local anonymous identifier.
    #[allow(
        clippy::unwrap_used,
        reason = "Mutex lock poison is unrecoverable — no meaningful recovery possible"
    )]
    pub fn get_anonymous_id() -> String {
        if let Some(v) = crate::config::with_config(|c| c.tracking_id.clone())
            && !v.is_empty()
        {
            return v;
        }
        // lock poison is unrecoverable
        let mut cached = ANON_ID.lock().unwrap();
        if let Some(v) = cached.as_ref() {
            return v.clone();
        }
        let computed = compute_anon_id();
        *cached = Some(computed.clone());
        computed
    }

    fn compute_anon_id() -> String {
        let dir = match find_project_root() {
            Some(p) => p,
            None => match std::env::current_dir() {
                Ok(p) => p,
                Err(e) => {
                    tracing::debug!(
                        target: "cognee.telemetry",
                        error = %e,
                        "could not resolve project root for .anon_id"
                    );
                    return "unknown-anonymous-id".to_string();
                }
            },
        };
        let path = dir.join(".anon_id");
        match read_or_create_id_file(&path, is_valid_anon_id, || Uuid::new_v4().to_string()) {
            IdFile::Found(id) | IdFile::Created(id) => id,
            // Rust-only hardening (SDK-2006): the file exists but is not a
            // regular, non-symlink file holding a UUID. Use a fresh id for
            // this process (cached in `ANON_ID`) and leave the file alone,
            // instead of writing through it as before. Python returns
            // "unknown-anonymous-id" when the read fails
            // (topoteretes/cognee@351fc3274 cognee/shared/utils.py:64-88).
            IdFile::Rejected(id) => id,
            IdFile::CreateFailed => "unknown-anonymous-id".to_string(),
        }
    }

    /// Walk up from `current_dir` looking for a `Cargo.toml`. Returns
    /// the first ancestor that contains one, or `None` if none is
    /// found before reaching the filesystem root.
    fn find_project_root() -> Option<PathBuf> {
        let start = std::env::current_dir().ok()?;
        let mut here: &Path = &start;
        loop {
            if here.join("Cargo.toml").is_file() {
                return Some(here.to_path_buf());
            }
            here = here.parent()?;
        }
    }

    /// Machine-local persistent identifier.
    #[allow(
        clippy::unwrap_used,
        reason = "Mutex lock poison is unrecoverable — no meaningful recovery possible"
    )]
    pub fn get_persistent_id() -> String {
        // lock poison is unrecoverable
        let mut cached = PERSISTENT_ID.lock().unwrap();
        if let Some(v) = cached.as_ref() {
            return v.clone();
        }
        let computed = compute_persistent_id();
        *cached = Some(computed.clone());
        computed
    }

    fn compute_persistent_id() -> String {
        let dir = match dirs::home_dir() {
            Some(p) => p.join(".cognee"),
            None => {
                tracing::debug!(
                    target: "cognee.telemetry",
                    "no home directory; falling back to anonymous id"
                );
                return get_anonymous_id();
            }
        };
        let path = dir.join(".persistent_id");
        // Seed from the anonymous id, as Python does
        // (topoteretes/cognee@351fc3274 cognee/shared/utils.py:109-112). The
        // anonymous id is either the validated `.anon_id` UUID, a fresh UUID,
        // or the configured `TRACKING_ID`, so nothing read through a planted
        // `.anon_id` can be persisted here.
        let seed = || {
            let id = get_anonymous_id();
            if id == "unknown-anonymous-id" {
                Uuid::new_v4().to_string()
            } else {
                id
            }
        };
        match read_or_create_id_file(&path, is_valid_persistent_id, seed) {
            IdFile::Found(id) | IdFile::Created(id) => id,
            // Rust-only hardening (SDK-2006): unacceptable file, left alone.
            IdFile::Rejected(id) => id,
            // Python falls back to the anonymous id when the write fails
            // (topoteretes/cognee@351fc3274 cognee/shared/utils.py:117-119).
            IdFile::CreateFailed => get_anonymous_id(),
        }
    }

    /// Outcome of [`read_or_create_id_file`].
    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum IdFile {
        /// An existing regular file held an acceptable id.
        Found(String),
        /// The file did not exist and was created holding this fresh id.
        Created(String),
        /// The path exists but is a symlink, not a regular file, unreadable,
        /// too long or holds an unacceptable value. It was left untouched;
        /// the fresh id is for this process only.
        Rejected(String),
        /// The file did not exist and could not be created.
        CreateFailed,
    }

    /// Longest `.persistent_id` value accepted (see [`is_valid_persistent_id`]).
    const MAX_PERSISTENT_ID_BYTES: usize = 256;

    /// Longest id file we read: [`MAX_PERSISTENT_ID_BYTES`] plus slack for
    /// surrounding whitespace (a trailing newline from a hand-edited file).
    const MAX_ID_FILE_BYTES: u64 = 512;

    /// `.anon_id` is only ever written by cognee with a uuid4.
    fn is_valid_anon_id(id: &str) -> bool {
        Uuid::parse_str(id).is_ok()
    }

    /// `.persistent_id` is seeded from `get_anonymous_id()`, which returns
    /// `TRACKING_ID` verbatim when set, in both SDKs
    /// (topoteretes/cognee@351fc3274 cognee/shared/utils.py:73-75,109-114),
    /// so the file may legitimately hold any operator-chosen string — spaces
    /// (`acme corp`) and non-ASCII included. Accept what that writer
    /// produces: the (already UTF-8-checked, trimmed) value must be
    /// non-empty, at most [`MAX_PERSISTENT_ID_BYTES`] bytes and free of
    /// control characters. Anything narrower would reject the file this very
    /// code wrote and flip the persistent id on the next run. The symlink /
    /// regular-file / size checks in [`read_or_create_id_file`] still apply.
    pub(crate) fn is_valid_persistent_id(id: &str) -> bool {
        !id.is_empty() && id.len() <= MAX_PERSISTENT_ID_BYTES && !id.chars().any(char::is_control)
    }

    /// Read an id file without following symlinks, or create it if absent.
    ///
    /// Rust-only hardening (SDK-2006): Python reads and writes these files
    /// through symlinks (`is_file()` / `read_text()` / `write_text()`), so a
    /// planted `.anon_id` symlink could be truncated or exfiltrated as the
    /// id. Here the existing file must be a regular file (the final component
    /// is opened with `O_NOFOLLOW` on unix), at most [`MAX_ID_FILE_BYTES`],
    /// and its trimmed content must pass `valid`. A new file is written to a
    /// uniquely named sibling opened with `create_new` (`O_EXCL`) plus
    /// `O_NOFOLLOW`, then renamed into place, so nothing is ever written
    /// through a symlink. A fresh id that `valid` would reject on the next
    /// read (e.g. a `TRACKING_ID` seed over the length cap) is not persisted
    /// and is returned as [`IdFile::Rejected`]: it comes from configuration,
    /// so it is the same on the next run without a file, whereas writing it
    /// would make that run reject the file. Results differ from Python only
    /// in those cases.
    pub(crate) fn read_or_create_id_file(
        path: &Path,
        valid: fn(&str) -> bool,
        fresh: impl FnOnce() -> String,
    ) -> IdFile {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_file() => match read_id_no_follow(path, valid) {
                Some(id) => IdFile::Found(id),
                None => reject(path, fresh),
            },
            Ok(_) => reject(path, fresh),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let id = fresh();
                if !valid(id.trim()) {
                    tracing::debug!(
                        target: "cognee.telemetry",
                        path = %path.display(),
                        "not persisting an id the file reader would reject"
                    );
                    return IdFile::Rejected(id);
                }
                match create_id_file(path, &id) {
                    Ok(()) => IdFile::Created(id),
                    Err(e) => {
                        tracing::debug!(
                            target: "cognee.telemetry",
                            error = %e,
                            path = %path.display(),
                            "could not write id file"
                        );
                        IdFile::CreateFailed
                    }
                }
            }
            Err(_) => reject(path, fresh),
        }
    }

    fn reject(path: &Path, fresh: impl FnOnce() -> String) -> IdFile {
        tracing::debug!(
            target: "cognee.telemetry",
            path = %path.display(),
            "ignoring id file that is not a regular file holding a valid id"
        );
        IdFile::Rejected(fresh())
    }

    fn read_id_no_follow(path: &Path, valid: fn(&str) -> bool) -> Option<String> {
        use std::io::Read;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // O_NONBLOCK: a FIFO swapped in after the lstat must not hang.
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(path).ok()?;
        if !file.metadata().ok()?.file_type().is_file() {
            return None;
        }
        let mut buf = Vec::new();
        file.take(MAX_ID_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .ok()?;
        if buf.len() as u64 > MAX_ID_FILE_BYTES {
            return None;
        }
        let id = std::str::from_utf8(&buf).ok()?.trim();
        valid(id).then(|| id.to_string())
    }

    fn create_id_file(path: &Path, id: &str) -> std::io::Result<()> {
        use std::io::Write;
        let dir = path.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "id file has no parent")
        })?;
        std::fs::create_dir_all(dir)?;
        let file_name = path.file_name().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "id file has no name")
        })?;
        let mut tmp_name = file_name.to_os_string();
        tmp_name.push(format!(
            ".tmp.{}.{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        let tmp = dir.join(tmp_name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let result = options
            .open(&tmp)
            .and_then(|mut file| file.write_all(id.as_bytes()))
            // `rename` replaces the directory entry itself, never a symlink's target.
            .and_then(|()| std::fs::rename(&tmp, path));
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    /// Computed tracking ids, keyed by `(key, salt)`. PBKDF2 at 100k
    /// iterations costs tens of milliseconds, so it runs once per distinct
    /// key/salt pair instead of once per event. Bounded: a process sees a
    /// handful of keys, and the map is simply cleared if that ever grows.
    #[allow(clippy::type_complexity)]
    static TRACKING_CACHE: Lazy<Mutex<HashMap<(String, Vec<u8>), String>>> =
        Lazy::new(|| Mutex::new(HashMap::new()));
    const TRACKING_CACHE_CAP: usize = 16;

    /// PBKDF2-HMAC-SHA256 hash of the LLM API key registered for this process
    /// (see [`super::LlmKeyRegistration`]) with a configurable salt. Returns
    /// `"ak_<32-hex-chars>"` when exactly one distinct non-empty key is
    /// registered, empty string otherwise.
    ///
    /// Evaluated at every event (decision 11) against the keys registered
    /// *now*. The hash is cached per key and salt and computed **outside**
    /// the cache lock, so concurrent events never queue behind a PBKDF2 run.
    pub fn get_api_key_tracking_id() -> String {
        let salt = crate::config::with_config(|c| c.api_key_tracking_salt.clone());
        api_key_tracking_id_with_salt(salt.as_deref())
    }

    /// [`get_api_key_tracking_id`] with the salt already resolved (the
    /// dispatcher reads the configuration once per event).
    #[allow(
        clippy::expect_used,
        reason = "PBKDF2 with dklen=16 ≤ SHA256 output=32 is mathematically guaranteed to succeed"
    )]
    #[allow(
        clippy::unwrap_used,
        reason = "Mutex lock poison is unrecoverable — no meaningful recovery possible"
    )]
    pub(crate) fn api_key_tracking_id_with_salt(salt: Option<&str>) -> String {
        let Some(key) = super::registered_key() else {
            return String::new();
        };
        let salt: Vec<u8> = salt.map_or_else(|| DEFAULT_SALT.to_vec(), |s| s.as_bytes().to_vec());
        let cache_key = (key, salt);
        // lock poison is unrecoverable
        if let Some(id) = TRACKING_CACHE.lock().unwrap().get(&cache_key) {
            return id.clone();
        }
        let mut out = [0u8; DKLEN];
        // PBKDF2 with dklen ≤ HMAC-SHA256 output (32) cannot fail.
        pbkdf2::<Hmac<Sha256>>(cache_key.0.as_bytes(), &cache_key.1, ITERATIONS, &mut out)
            .expect("dklen 16 ≤ Sha256 output 32 — invariant holds");
        let id = format!("ak_{}", hex::encode(out));
        // lock poison is unrecoverable
        let mut cache = TRACKING_CACHE.lock().unwrap();
        if cache.len() >= TRACKING_CACHE_CAP {
            cache.clear();
        }
        cache.insert(cache_key, id.clone());
        id
    }
}

#[cfg(not(feature = "telemetry"))]
mod inner {
    /// Noop stub returned when the `telemetry` feature is disabled.
    pub fn get_anonymous_id() -> String {
        String::new()
    }
    /// Noop stub returned when the `telemetry` feature is disabled.
    pub fn get_persistent_id() -> String {
        String::new()
    }
    /// Noop stub returned when the `telemetry` feature is disabled.
    pub fn get_api_key_tracking_id() -> String {
        String::new()
    }
}

/// Project-local anonymous identifier (uuid4, file-backed at
/// `<project_root>/.anon_id`). Honours the `tracking_id` override of the
/// process [`TelemetryConfig`](crate::TelemetryConfig) (`TRACKING_ID`).
pub use inner::get_anonymous_id;
/// Deterministic PBKDF2-HMAC-SHA256 hash of the registered LLM API key (see
/// [`LlmKeyRegistration`] / [`set_llm_api_key`]), with a configurable salt.
/// Stable across machines for the same key. Empty when no key, or more than
/// one distinct key, is registered.
pub use inner::get_api_key_tracking_id;
/// Machine-local persistent identifier (uuid4, file-backed at
/// `~/.cognee/.persistent_id`).
pub use inner::get_persistent_id;
// --- LLM key registry ---------------------------------------------------------
//
// `api_key_tracking_id` identifies *which key* a process uses. Events are
// emitted from code that has no handle on the configuration (pipeline, search,
// session), so keys are registered process-wide by whoever resolves them: each
// live `ComponentManager` holds an `LlmKeyRegistration`, and embedders without
// one call `set_llm_api_key`. A registration disappears with its owner, so a
// dropped handle's key never lingers.
//
// When every live registration agrees on one key, that key is reported. When
// live handles use *different* keys, the process-wide events cannot be
// attributed to either, so the id is reported empty rather than mislabelled.

/// Slot used by [`set_llm_api_key`].
const PROCESS_SLOT: u64 = 0;

struct KeyRegistry {
    next: u64,
    live: BTreeMap<u64, String>,
}

static KEYS: Mutex<KeyRegistry> = Mutex::new(KeyRegistry {
    next: PROCESS_SLOT + 1,
    live: BTreeMap::new(),
});

#[allow(
    clippy::unwrap_used,
    reason = "Mutex lock poison is unrecoverable — no meaningful recovery possible"
)]
fn set_slot(slot: u64, key: Option<&str>) {
    // lock poison is unrecoverable
    let mut keys = KEYS.lock().unwrap();
    match key.filter(|k| !k.is_empty()) {
        Some(key) => {
            keys.live.insert(slot, key.to_string());
        }
        None => {
            keys.live.remove(&slot);
        }
    }
}

/// The key to report: the one distinct non-empty key among the live
/// registrations, or `None` when there is none or they disagree.
#[cfg_attr(not(feature = "telemetry"), allow(dead_code))]
#[allow(
    clippy::unwrap_used,
    reason = "Mutex lock poison is unrecoverable — no meaningful recovery possible"
)]
fn registered_key() -> Option<String> {
    // lock poison is unrecoverable
    let keys = KEYS.lock().unwrap();
    let mut values = keys.live.values();
    let first = values.next()?;
    values.all(|k| k == first).then(|| first.clone())
}

/// A live registration of the LLM API key one configuration uses, for
/// `api_key_tracking_id`. Dropping it unregisters the key.
///
/// cognee's `ComponentManager` holds one, updated whenever its configuration
/// changes, so the resolved `llm.api_key` (env, config file or code) is the one
/// reported — never the raw `LLM_API_KEY` environment variable. See the module
/// docs for how several live registrations combine.
#[derive(Debug)]
pub struct LlmKeyRegistration {
    slot: u64,
}

impl LlmKeyRegistration {
    /// Register `key` (`None` or empty registers nothing yet).
    #[allow(
        clippy::unwrap_used,
        reason = "Mutex lock poison is unrecoverable — no meaningful recovery possible"
    )]
    #[must_use = "the key is unregistered when the registration is dropped"]
    pub fn new(key: Option<&str>) -> Self {
        let slot = {
            // lock poison is unrecoverable
            let mut keys = KEYS.lock().unwrap();
            let slot = keys.next;
            keys.next += 1;
            slot
        };
        set_slot(slot, key);
        Self { slot }
    }

    /// Replace the registered key (`None` or empty clears it).
    pub fn update(&self, key: Option<&str>) {
        set_slot(self.slot, key);
    }

    /// The key this registration currently holds.
    #[allow(
        clippy::unwrap_used,
        reason = "Mutex lock poison is unrecoverable — no meaningful recovery possible"
    )]
    #[must_use]
    pub fn registered(&self) -> Option<String> {
        // lock poison is unrecoverable
        KEYS.lock().unwrap().live.get(&self.slot).cloned()
    }
}

impl Drop for LlmKeyRegistration {
    fn drop(&mut self) {
        set_slot(self.slot, None);
    }
}

/// Register the process-level LLM API key, for embedders that call
/// [`send_telemetry`](crate::send_telemetry) without a `ComponentManager`
/// (which registers its own key through [`LlmKeyRegistration`]). `None` or
/// empty clears it. Combines with live registrations as described above.
pub fn set_llm_api_key(key: Option<&str>) {
    set_slot(PROCESS_SLOT, key);
}

/// Test-only cache-buster re-export. Gated by `debug_assertions` so it
/// is not exposed in release builds; integration tests under
/// `crates/telemetry/tests/` need this because the `pub(crate)`
/// `reset_caches_for_test` is not reachable from a separate test
/// binary.
#[cfg(all(any(test, debug_assertions), feature = "telemetry"))]
#[doc(hidden)]
pub use inner::__test_only_reset_caches;

#[cfg(feature = "telemetry")]
pub(crate) use inner::api_key_tracking_id_with_salt as inner_api_key_tracking_id_with_salt;

#[cfg(all(test, feature = "telemetry"))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
#[allow(
    clippy::disallowed_methods,
    reason = "tests drive configuration through the process env"
)]
mod ids_tests {
    use super::*;
    use crate::{TelemetryConfig, configure, current_config};
    use serial_test::serial;
    use tempfile::TempDir;

    /// Restores HOME, the process telemetry configuration and the registered
    /// LLM key around each test, so tests do not leak into each other.
    ///
    /// Soundness: every env mutation is gated by `#[serial]`, so no other test
    /// in this crate is reading or writing HOME while this guard is alive.
    struct Guard {
        home: Option<String>,
        config: TelemetryConfig,
    }
    impl Guard {
        fn snapshot() -> Self {
            Self {
                home: std::env::var("HOME").ok(),
                config: current_config(),
            }
        }
    }
    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: the `#[serial]` attribute on every test that constructs a
            //   `Guard` guarantees no concurrent reader/writer of HOME.
            unsafe {
                match &self.home {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
            }
            let _ = &self.config;
            crate::reset_to_env();
            set_llm_api_key(None);
        }
    }

    fn with_salt(salt: Option<&str>) {
        configure(TelemetryConfig {
            api_key_tracking_salt: salt.map(str::to_string),
            ..current_config()
        });
    }

    #[test]
    #[serial]
    fn ak_format_invariants() {
        let _g = Guard::snapshot();
        with_salt(None);
        set_llm_api_key(Some("sk-test"));
        let id = get_api_key_tracking_id();
        assert!(id.starts_with("ak_"));
        assert_eq!(id.len(), 35);
        assert!(
            id[3..]
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
    }

    #[test]
    #[serial]
    fn no_registered_key_returns_empty() {
        let _g = Guard::snapshot();
        set_llm_api_key(None);
        assert_eq!(get_api_key_tracking_id(), "");
        set_llm_api_key(Some(""));
        assert_eq!(get_api_key_tracking_id(), "", "empty key clears");
    }

    /// The key is the registered one, never the `LLM_API_KEY` env var.
    #[test]
    #[serial]
    fn llm_api_key_env_var_is_not_read() {
        let _g = Guard::snapshot();
        set_llm_api_key(None);
        // SAFETY: `#[serial]` ordering, see Guard.
        unsafe { std::env::set_var("LLM_API_KEY", "sk-from-env") };
        let id = get_api_key_tracking_id();
        // SAFETY: still inside the same serial section.
        unsafe { std::env::remove_var("LLM_API_KEY") };
        assert_eq!(id, "");
    }

    /// A registration's key is reported while it lives, and disappears with
    /// it; disagreeing live keys are reported as unattributable (empty).
    #[test]
    #[serial]
    fn registrations_combine_and_unregister_on_drop() {
        let _g = Guard::snapshot();
        with_salt(None);
        set_llm_api_key(None);
        set_llm_api_key(Some("sk-a"));
        let id_a = get_api_key_tracking_id();
        set_llm_api_key(None);

        let a = super::LlmKeyRegistration::new(Some("sk-a"));
        assert_eq!(get_api_key_tracking_id(), id_a, "one live key is reported");
        let same = super::LlmKeyRegistration::new(Some("sk-a"));
        assert_eq!(
            get_api_key_tracking_id(),
            id_a,
            "agreeing keys are reported"
        );
        let b = super::LlmKeyRegistration::new(Some("sk-b"));
        assert_eq!(
            get_api_key_tracking_id(),
            "",
            "disagreeing keys are not attributed"
        );
        drop(a);
        drop(same);
        let id_b = get_api_key_tracking_id();
        assert!(id_b.starts_with("ak_") && id_b != id_a, "only b remains");
        b.update(None);
        assert_eq!(get_api_key_tracking_id(), "", "a cleared key is gone");
        drop(b);
        assert_eq!(get_api_key_tracking_id(), "", "nothing lingers after drop");
    }

    #[test]
    #[serial]
    fn full_key_used_not_visible_tail() {
        // Two keys sharing the last 4 chars must produce different
        // tracking ids — the whole key is hashed, not just the visible
        // tail. Mirror of Python's
        // `test_api_key_tracking_id_uses_full_key_not_visible_tail`.
        let _g = Guard::snapshot();
        with_salt(None);
        set_llm_api_key(Some("sk-aaaaaaaaaaaaaa1234"));
        let id_a = get_api_key_tracking_id();
        set_llm_api_key(Some("sk-bbbbbbbbbbbbbb1234"));
        let id_b = get_api_key_tracking_id();
        assert_ne!(id_a, id_b);
    }

    #[test]
    #[serial]
    fn deployment_salt_changes_id() {
        // Mirror of Python's
        // `test_api_key_tracking_id_supports_deployment_salt`.
        let _g = Guard::snapshot();
        set_llm_api_key(Some("sk-test"));
        with_salt(None);
        let default_id = get_api_key_tracking_id();
        with_salt(Some("private-salt-2026"));
        let custom_id = get_api_key_tracking_id();
        assert_ne!(default_id, custom_id);
        // Back to the default salt: the default id again (cache keyed by salt).
        with_salt(None);
        assert_eq!(get_api_key_tracking_id(), default_id);
    }

    #[test]
    #[serial]
    fn persistent_id_create_then_stable() {
        let _g = Guard::snapshot();
        let dir = TempDir::new().expect("tempdir");
        // SAFETY: `#[serial]` ordering.
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        // Wipe the cache so the test re-reads the (new) HOME.
        super::inner::reset_caches_for_test();

        let first = get_persistent_id();
        assert!(!first.is_empty());
        assert!(uuid::Uuid::parse_str(&first).is_ok());

        // File should now exist.
        let path = dir.path().join(".cognee").join(".persistent_id");
        assert!(path.exists());
        let on_disk = std::fs::read_to_string(&path).expect("persistent_id file readable");
        assert_eq!(on_disk.trim(), first);

        // Wipe cache; second call should read the same file.
        super::inner::reset_caches_for_test();
        let second = get_persistent_id();
        assert_eq!(first, second);
    }

    #[test]
    #[serial]
    fn tracking_id_overrides_anon_id() {
        let _g = Guard::snapshot();
        configure(TelemetryConfig {
            tracking_id: Some("fixed-anon-12345".into()),
            ..current_config()
        });
        super::inner::reset_caches_for_test();
        assert_eq!(get_anonymous_id(), "fixed-anon-12345");
    }

    #[test]
    #[serial]
    fn empty_tracking_id_does_not_override() {
        let _g = Guard::snapshot();
        let dir = TempDir::new().expect("tempdir");
        // SAFETY: `#[serial]` ordering.
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        configure(TelemetryConfig {
            tracking_id: Some(String::new()),
            ..current_config()
        });
        super::inner::reset_caches_for_test();
        let id = get_anonymous_id();
        assert_ne!(id, ""); // empty tracking id is treated as unset
    }

    // --- SDK-2006: planted id-file symlinks ------------------------------

    /// Runs the anonymous-id lookup from inside `root` (which holds a
    /// `Cargo.toml`, so it is the project root) and restores the cwd.
    #[cfg(unix)]
    fn anon_id_from(root: &std::path::Path) -> String {
        struct Cwd(std::path::PathBuf);
        impl Drop for Cwd {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        std::fs::write(root.join("Cargo.toml"), "[package]\n").unwrap();
        let _cwd = Cwd(std::env::current_dir().unwrap());
        std::env::set_current_dir(root).unwrap();
        configure(TelemetryConfig {
            tracking_id: None,
            ..current_config()
        });
        super::inner::reset_caches_for_test();
        get_anonymous_id()
    }

    /// A `.anon_id` symlink to a file that is not valid UTF-8 used to make
    /// the read fail and the fresh id get written *through* the link,
    /// truncating the target. Invalid UTF-8 (not a 0200 file) so the read
    /// fails even when the suite runs as root.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn anon_id_symlink_target_is_never_overwritten() {
        let _g = Guard::snapshot();
        let dir = TempDir::new().unwrap();
        let victim = dir.path().join("victim.db");
        let content = b"\xff\xfe\x00 precious binary".to_vec();
        std::fs::write(&victim, &content).unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join(".anon_id")).unwrap();

        let id = anon_id_from(dir.path());

        assert_eq!(std::fs::read(&victim).unwrap(), content, "victim untouched");
        assert!(
            uuid::Uuid::parse_str(&id).is_ok(),
            "fresh in-memory id: {id}"
        );
        assert!(
            std::fs::symlink_metadata(dir.path().join(".anon_id"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "the planted link is left alone"
        );
    }

    /// A `.anon_id` symlink to a readable text file must not turn that
    /// file's content into the reported anonymous id.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn anon_id_symlink_target_content_is_not_reported() {
        let _g = Guard::snapshot();
        let dir = TempDir::new().unwrap();
        let secret = dir.path().join("secret.txt");
        std::fs::write(&secret, "TOPSECRET").unwrap();
        std::os::unix::fs::symlink(&secret, dir.path().join(".anon_id")).unwrap();

        let id = anon_id_from(dir.path());

        assert_ne!(id, "TOPSECRET");
        assert!(
            uuid::Uuid::parse_str(&id).is_ok(),
            "fresh in-memory id: {id}"
        );
    }

    /// A dangling `.anon_id` symlink must not create its target.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn anon_id_dangling_symlink_creates_nothing() {
        let _g = Guard::snapshot();
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("created-by-cognee");
        std::os::unix::fs::symlink(&target, dir.path().join(".anon_id")).unwrap();

        let id = anon_id_from(dir.path());

        assert!(!target.exists(), "symlink target was created");
        assert!(uuid::Uuid::parse_str(&id).is_ok());
    }

    /// A regular `.anon_id` holding a UUID is reused; a missing one is created.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn anon_id_regular_file_is_created_then_reused() {
        let _g = Guard::snapshot();
        let dir = TempDir::new().unwrap();
        let first = anon_id_from(dir.path());
        let on_disk = std::fs::read_to_string(dir.path().join(".anon_id")).unwrap();
        assert_eq!(on_disk, first);
        assert_eq!(anon_id_from(dir.path()), first, "reused after cache reset");
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "temp file left behind: {leftovers:?}");
    }

    /// Same for `~/.cognee/.persistent_id`: a planted symlink to a binary
    /// file is neither overwritten with the seeded id nor reported.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn persistent_id_symlink_target_is_never_overwritten() {
        let _g = Guard::snapshot();
        let dir = TempDir::new().unwrap();
        // SAFETY: `#[serial]` ordering.
        unsafe { std::env::set_var("HOME", dir.path()) };
        // A tracking id keeps the seed away from this crate's own `.anon_id`.
        configure(TelemetryConfig {
            tracking_id: Some("fixed-anon-12345".into()),
            ..current_config()
        });
        let cognee = dir.path().join(".cognee");
        std::fs::create_dir_all(&cognee).unwrap();
        let victim = dir.path().join("victim.db");
        let content = b"\xff\xfe\x00 precious binary".to_vec();
        std::fs::write(&victim, &content).unwrap();
        std::os::unix::fs::symlink(&victim, cognee.join(".persistent_id")).unwrap();
        super::inner::reset_caches_for_test();

        let id = get_persistent_id();

        assert_eq!(std::fs::read(&victim).unwrap(), content, "victim untouched");
        assert_eq!(id, "fixed-anon-12345", "falls back to the seed in memory");
    }

    /// A non-UUID `.persistent_id` seeded from `TRACKING_ID` (by either SDK)
    /// is kept, for parity with Python.
    #[test]
    #[serial]
    fn persistent_id_keeps_tracking_id_seeded_value() {
        let _g = Guard::snapshot();
        let dir = TempDir::new().unwrap();
        // SAFETY: `#[serial]` ordering.
        unsafe { std::env::set_var("HOME", dir.path()) };
        let cognee = dir.path().join(".cognee");
        std::fs::create_dir_all(&cognee).unwrap();
        std::fs::write(cognee.join(".persistent_id"), "my-team_id.42\n").unwrap();
        super::inner::reset_caches_for_test();

        assert_eq!(get_persistent_id(), "my-team_id.42");
    }

    /// The ids this code writes into `.persistent_id` from `TRACKING_ID`
    /// (spaces, non-ASCII, longer than 64 bytes) must read back unchanged on
    /// the next run, rather than being rejected and replaced each run.
    #[test]
    #[serial]
    fn persistent_id_round_trips_operator_chosen_tracking_ids() {
        let _g = Guard::snapshot();
        let long = "team-".repeat(40); // 200 bytes
        for tracking_id in ["acme corp", "équipe-données 東京", long.as_str()] {
            let dir = TempDir::new().unwrap();
            // SAFETY: `#[serial]` ordering.
            unsafe { std::env::set_var("HOME", dir.path()) };
            configure(TelemetryConfig {
                tracking_id: Some(tracking_id.into()),
                ..current_config()
            });
            super::inner::reset_caches_for_test();
            assert_eq!(get_persistent_id(), tracking_id, "first run (seeded)");
            let path = dir.path().join(".cognee").join(".persistent_id");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), tracking_id);

            // Next run with a different anonymous id: the file must win.
            configure(TelemetryConfig {
                tracking_id: Some("other-run".into()),
                ..current_config()
            });
            super::inner::reset_caches_for_test();
            assert_eq!(get_persistent_id(), tracking_id, "second run (from file)");
        }
    }

    /// Values the widened `.persistent_id` rule still refuses are left on
    /// disk untouched; a seed the reader would refuse is never written.
    #[test]
    fn persistent_id_rule_rejects_control_chars_and_oversize() {
        use super::inner::{IdFile, read_or_create_id_file};
        let dir = TempDir::new().unwrap();
        let valid = super::inner::is_valid_persistent_id;
        let fresh = || "fresh".to_string();

        let ctl = dir.path().join("ctl");
        std::fs::write(&ctl, "bad\u{1b}[31mid").unwrap();
        assert_eq!(
            read_or_create_id_file(&ctl, valid, fresh),
            IdFile::Rejected("fresh".into())
        );

        let long = dir.path().join("long");
        std::fs::write(&long, "x".repeat(257)).unwrap();
        assert_eq!(
            read_or_create_id_file(&long, valid, fresh),
            IdFile::Rejected("fresh".into())
        );

        let unwritten = dir.path().join("unwritten");
        let oversized = "y".repeat(300);
        assert_eq!(
            read_or_create_id_file(&unwritten, valid, || oversized.clone()),
            IdFile::Rejected(oversized.clone())
        );
        assert!(!unwritten.exists(), "unreadable seed must not be persisted");
    }

    #[test]
    fn id_file_rejects_bad_content_and_leaves_it() {
        use super::inner::{IdFile, read_or_create_id_file};
        let dir = TempDir::new().unwrap();
        let uuid_ok = |s: &str| uuid::Uuid::parse_str(s).is_ok();
        let fresh = || "fresh".to_string();

        let not_uuid = dir.path().join("not_uuid");
        std::fs::write(&not_uuid, "hello").unwrap();
        assert_eq!(
            read_or_create_id_file(&not_uuid, uuid_ok, fresh),
            IdFile::Rejected("fresh".into())
        );
        assert_eq!(std::fs::read_to_string(&not_uuid).unwrap(), "hello");

        let huge = dir.path().join("huge");
        let big = format!("{}\n{}", uuid::Uuid::new_v4(), "x".repeat(10_000));
        std::fs::write(&huge, &big).unwrap();
        assert_eq!(
            read_or_create_id_file(&huge, |_| true, fresh),
            IdFile::Rejected("fresh".into())
        );
        assert_eq!(std::fs::read_to_string(&huge).unwrap(), big);

        let missing = dir.path().join("sub").join("missing");
        let id = uuid::Uuid::new_v4().to_string();
        assert_eq!(
            read_or_create_id_file(&missing, uuid_ok, || id.clone()),
            IdFile::Created(id.clone())
        );
        assert_eq!(
            read_or_create_id_file(&missing, uuid_ok, fresh),
            IdFile::Found(id)
        );
    }
}
