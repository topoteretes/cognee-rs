//! File-system helpers for cognee logging.
//!
//! Three pure file-system helpers used by `init_logging` (task 06-05):
//!
//! 1. [`resolve_logs_dir`] picks a writable directory for log files,
//!    matching the Python priority list and falling back to
//!    `/tmp/cognee_logs` on edge devices where `$HOME` is read-only.
//! 2. [`propagate_log_file_name`] generates a timestamped filename
//!    on first call, stashes it in `LOG_FILE_NAME`, and returns the
//!    same path on every subsequent call (or inherited child process)
//!    so multiple processes append to one file (decision 5).
//! 3. [`cleanup_old_logs`] deletes `*.log` files in the logs
//!    directory beyond `max_files`, oldest first. Runs once at
//!    startup (decision 11).
//!
//! None of these touch `tracing::subscriber`; tests can exercise them
//! without installing a global subscriber.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Resolve the directory for log files, with fallback.
///
/// Priority:
/// 1. `cfg.logs_dir_override` (set from `COGNEE_LOGS_DIR`).
/// 2. `~/.cognee/logs` (default).
/// 3. `/tmp/cognee_logs` (last-resort fallback).
/// 4. `None` — file logging is silently skipped.
///
/// Each candidate is `mkdir -p`'d and tested with a write probe
/// (create-and-delete a uniquely named `.cognee_write_probe.*`). The
/// shared `/tmp/cognee_logs` fallback must also be owned by the current
/// user and not world-writable (see [`try_shared_candidate`]). The probe is more
/// reliable than `unix::PermissionsExt` on Android's
/// `/data/local/tmp`, which has unusual perm bits.
///
/// The caller (`init_logging`) is responsible for warning the user
/// when all candidates fail; this function stays free of subscriber
/// interaction so tests can run before any subscriber is installed.
///
/// Reference: `cognee/shared/logging_utils.py:103-132`.
pub fn resolve_logs_dir(cfg: &crate::LoggingConfig) -> Option<PathBuf> {
    // 1. Explicit override (COGNEE_LOGS_DIR).
    if let Some(ref override_dir) = cfg.logs_dir_override
        && let Some(p) = try_candidate(override_dir)
    {
        return Some(p);
    }

    // 2. ~/.cognee/logs.
    if let Some(home) = dirs::home_dir() {
        let candidate = home.join(".cognee").join("logs");
        if let Some(p) = try_candidate(&candidate) {
            return Some(p);
        }
    }

    // 3. /tmp/cognee_logs.
    let tmp_candidate = PathBuf::from("/tmp").join("cognee_logs");
    if let Some(p) = try_shared_candidate(&tmp_candidate) {
        return Some(p);
    }

    None
}

/// [`try_candidate`] for the shared `/tmp/cognee_logs` fallback, which any
/// local user can create first. On unix the directory must be a real
/// directory (not a symlink) owned by the effective uid and not
/// world-writable (group-write is fine: umask 0002 gives 0775); otherwise
/// it is skipped and, with no other candidate, file logging is skipped
/// through `init_logging`'s all-candidates-failed warning.
///
/// Rust-only hardening (SDK-2006): Python accepts any `/tmp/cognee_logs` it
/// can write to (topoteretes/cognee@351fc3274
/// cognee/shared/logging_utils.py:103-132), so results differ only when the
/// directory belongs to another user or is world-writable. User-chosen
/// candidates (`COGNEE_LOGS_DIR`, `~/.cognee/logs`) are not mode-checked.
fn try_shared_candidate(dir: &Path) -> Option<PathBuf> {
    if fs::create_dir_all(dir).is_err() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(dir).ok()?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if !meta.file_type().is_dir() || meta.uid() != euid || meta.mode() & 0o002 != 0 {
            return None;
        }
    }
    try_candidate(dir)
}

/// Try a single candidate directory: `mkdir -p` then a write probe.
/// Returns `Some(dir)` on success, `None` on any failure.
///
/// The probe gets a unique name and is opened with `create_new`
/// (`O_EXCL`) plus `O_NOFOLLOW`, so a symlink planted under a fixed name
/// is never followed or truncated (SDK-2006; Python probes with
/// `os.access` and writes nothing).
fn try_candidate(dir: &Path) -> Option<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

    if fs::create_dir_all(dir).is_err() {
        return None;
    }
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let probe = dir.join(format!(
        ".cognee_write_probe.{}.{nanos}.{}",
        std::process::id(),
        PROBE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    match options.open(&probe) {
        Ok(_) => {
            // Best-effort cleanup; ignore errors.
            let _ = fs::remove_file(&probe);
            Some(dir.to_path_buf())
        }
        Err(_) => None,
    }
}

/// Resolve the active log file path for this process.
///
/// On first call within a process: generates
/// `<dir>/<YYYY-MM-DD_HH-MM-SS>.log`, writes the absolute path to
/// `LOG_FILE_NAME` via [`std::env::set_var`], and returns it. On
/// subsequent calls (and in child processes that inherit
/// `LOG_FILE_NAME`), reads the env var back and returns the stored
/// path — making the function idempotent within and across
/// processes.
///
/// # Multi-process note
///
/// Child processes that inherit `LOG_FILE_NAME` from the parent will
/// return the parent's filename on first call, so all processes
/// append to a single file. There is **no** rotation lock —
/// concurrent rotation by `tracing-appender` from multiple processes
/// may corrupt files. This is intentional Python parity (see
/// `docs/telemetry/06-file-logging-rotation.md` "Multi-Process
/// Coordination").
///
/// Reference: `cognee/shared/logging_utils.py:511-519`.
#[allow(
    clippy::disallowed_methods,
    reason = "env-only by design: LOG_FILE_NAME hands the shared log file to child processes"
)]
pub fn propagate_log_file_name(dir: &Path) -> PathBuf {
    // Idempotent: if LOG_FILE_NAME is already set (this process or a
    // parent), reuse it verbatim.
    if let Ok(existing) = std::env::var("LOG_FILE_NAME")
        && !existing.is_empty()
    {
        return PathBuf::from(existing);
    }

    // Generate a fresh timestamped filename matching Python's
    // `%Y-%m-%d_%H-%M-%S` strftime format.
    let stamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
    let mut path = dir.join(format!("{stamp}.log"));

    // Touch the file so canonicalize() can resolve it. Failure is
    // not fatal — we still publish the non-canonical path so the
    // appender has a target.
    let _ = fs::OpenOptions::new().create(true).append(true).open(&path);

    // Canonicalize to an absolute path so child processes inheriting
    // LOG_FILE_NAME do not need to know the parent's CWD.
    if let Ok(canon) = fs::canonicalize(&path) {
        path = canon;
    }

    // Safety: env mutation is process-global. Callers that race two
    // `init_logging` invocations across threads must serialize, but
    // the runbook places this call exactly once at startup.
    // SAFETY: `std::env::set_var` is `unsafe` on edition 2024+; we
    // accept the documented multi-threaded risk here since
    // `init_logging` runs before any worker threads spawn.
    unsafe {
        std::env::set_var("LOG_FILE_NAME", &path);
    }

    path
}

/// Delete `*.log` files in `dir` beyond `max_files`, oldest first.
///
/// Errors are logged at `warn!` and swallowed; never propagated.
/// Called exactly once at startup from `init_logging` (decision 11).
///
/// Reference: `cognee/shared/logging_utils.py:271-308`.
pub fn cleanup_old_logs(dir: &Path, max_files: usize) {
    let entries = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(err) => {
            tracing::warn!(?dir, ?err, "failed to read logs directory for cleanup");
            return;
        }
    };

    // Collect every `*.log` file together with its mtime.
    let mut log_files: Vec<(PathBuf, SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.extension() != Some(OsStr::new("log")) {
            continue;
        }
        let mtime = match entry.metadata().and_then(|m| m.modified()) {
            Ok(t) => t,
            Err(err) => {
                tracing::warn!(?path, ?err, "failed to stat log file; skipping in cleanup");
                continue;
            }
        };
        log_files.push((path, mtime));
    }

    // Sort by mtime descending — newest first.
    log_files.sort_by_key(|b| std::cmp::Reverse(b.1));

    if log_files.len() <= max_files {
        return;
    }

    for (path, _) in log_files.into_iter().skip(max_files) {
        if let Err(err) = fs::remove_file(&path) {
            tracing::warn!(?path, ?err, "failed to delete old log file");
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
#[allow(
    clippy::disallowed_methods,
    reason = "tests drive configuration through the process env"
)]
mod tests {
    use super::*;
    use crate::{LogFormat, LogRotation, LoggingConfig};
    use std::time::Duration;
    use tempfile::tempdir;

    fn cfg_with_override(dir: Option<PathBuf>) -> LoggingConfig {
        LoggingConfig {
            console_stream: crate::ConsoleStream::Stdout,
            file_enabled: true,
            logs_dir_override: dir,
            log_file_name: None,
            rotation: LogRotation::Daily,
            format: LogFormat::Plain,
            backup_count: 5,
            max_files: 10,
            level_filter: None,
            max_bytes: None,
        }
    }

    #[test]
    fn resolve_logs_dir_uses_override() {
        let tmp = tempdir().expect("tempdir creates");
        let sub = tmp.path().join("custom_logs");
        let cfg = cfg_with_override(Some(sub.clone()));

        let resolved = resolve_logs_dir(&cfg).expect("override resolves");
        assert_eq!(resolved, sub);
        assert!(sub.is_dir(), "override dir is created (mkdir -p semantics)");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_logs_dir_falls_back_to_tmp() {
        // /proc on Linux is virtual; attempting to create a directory
        // there fails with EACCES/ENOENT, so the override is rejected
        // and we fall back through ~/.cognee/logs to /tmp/cognee_logs.
        // The home candidate may succeed on a developer machine, so
        // we accept either ~/.cognee/logs or /tmp/cognee_logs as
        // valid fallbacks — both are post-override.
        let bogus = PathBuf::from("/proc/cognee-logs-does-not-exist");
        let cfg = cfg_with_override(Some(bogus));

        let resolved = resolve_logs_dir(&cfg).expect("fallback resolves");
        assert_ne!(
            resolved,
            PathBuf::from("/proc/cognee-logs-does-not-exist"),
            "override was correctly rejected"
        );
        assert!(
            resolved.is_dir(),
            "fallback candidate exists: {}",
            resolved.display()
        );
    }

    #[test]
    #[serial_test::serial]
    fn propagate_log_file_name_generates_timestamped_when_unset() {
        // SAFETY: serial test owns LOG_FILE_NAME for its duration.
        unsafe {
            std::env::remove_var("LOG_FILE_NAME");
        }
        let tmp = tempdir().expect("tempdir creates");

        let path = propagate_log_file_name(tmp.path());

        let file_name = path
            .file_name()
            .and_then(|f| f.to_str())
            .expect("file name is utf-8");
        // chrono `%Y-%m-%d_%H-%M-%S` always produces zero-padded
        // fixed-width fields, so a length check + regex-like manual
        // scan is enough without pulling `regex`.
        assert_eq!(
            file_name.len(),
            "YYYY-MM-DD_HH-MM-SS.log".len(),
            "file_name = {file_name}",
        );
        assert!(file_name.ends_with(".log"));
        let stem = &file_name[..file_name.len() - ".log".len()];
        let bytes = stem.as_bytes();
        for (i, b) in bytes.iter().enumerate() {
            let expect_sep = matches!(i, 4 | 7 | 10 | 13 | 16);
            let expect_underscore = i == 10;
            if expect_underscore {
                assert_eq!(*b, b'_', "underscore at {i} in {stem}");
            } else if expect_sep {
                assert_eq!(*b, b'-', "dash at {i} in {stem}");
            } else {
                assert!(
                    b.is_ascii_digit(),
                    "digit at {i} in {stem}, got {}",
                    *b as char
                );
            }
        }

        let env_value = std::env::var("LOG_FILE_NAME").expect("env var set");
        assert_eq!(PathBuf::from(env_value), path);

        // Cleanup so other serial tests start clean.
        // SAFETY: still inside the serial section.
        unsafe {
            std::env::remove_var("LOG_FILE_NAME");
        }
    }

    #[test]
    #[serial_test::serial]
    fn propagate_log_file_name_is_idempotent_when_set() {
        let preset = PathBuf::from("/tmp/cognee-test-preset.log");
        // SAFETY: serial test owns LOG_FILE_NAME for its duration.
        unsafe {
            std::env::set_var("LOG_FILE_NAME", &preset);
        }
        let tmp = tempdir().expect("tempdir creates");

        let path = propagate_log_file_name(tmp.path());
        assert_eq!(path, preset);
        assert_eq!(
            std::env::var("LOG_FILE_NAME").expect("env var preserved"),
            preset.to_string_lossy()
        );

        // SAFETY: still inside the serial section.
        unsafe {
            std::env::remove_var("LOG_FILE_NAME");
        }
    }

    #[test]
    fn cleanup_old_logs_keeps_n_newest() {
        let tmp = tempdir().expect("tempdir creates");

        // Create 15 log files with increasing mtimes via sleep
        // (filetime is not a workspace dep; sleep-between-creates
        // is the documented fallback in the sub-doc).
        let mut paths = Vec::new();
        for i in 0..15 {
            let p = tmp.path().join(format!("log_{i:02}.log"));
            fs::File::create(&p).expect("create log file");
            paths.push(p);
            // 10ms gap is enough on every filesystem we target;
            // mtimes always differ.
            std::thread::sleep(Duration::from_millis(10));
        }

        cleanup_old_logs(tmp.path(), 10);

        // The 10 most recent are paths[5..15]; the 5 oldest
        // (paths[0..5]) should be gone.
        let mut remaining: Vec<_> = fs::read_dir(tmp.path())
            .expect("read tempdir")
            .flatten()
            .map(|e| e.path())
            .collect();
        remaining.sort();
        assert_eq!(remaining.len(), 10, "ten newest remain: {remaining:?}");
        for p in &paths[..5] {
            assert!(!p.exists(), "oldest file {} was deleted", p.display());
        }
        for p in &paths[5..] {
            assert!(p.exists(), "newer file {} survives", p.display());
        }
    }

    #[test]
    fn cleanup_old_logs_ignores_non_log_files() {
        let tmp = tempdir().expect("tempdir creates");

        let mut log_paths = Vec::new();
        for i in 0..12 {
            let p = tmp.path().join(format!("log_{i:02}.log"));
            fs::File::create(&p).expect("create log");
            log_paths.push(p);
            std::thread::sleep(Duration::from_millis(10));
        }

        let mut txt_paths = Vec::new();
        for i in 0..3 {
            let p = tmp.path().join(format!("note_{i}.txt"));
            fs::File::create(&p).expect("create txt");
            txt_paths.push(p);
        }

        cleanup_old_logs(tmp.path(), 10);

        let log_count = fs::read_dir(tmp.path())
            .expect("read tempdir")
            .flatten()
            .filter(|e| e.path().extension() == Some(OsStr::new("log")))
            .count();
        let txt_count = fs::read_dir(tmp.path())
            .expect("read tempdir")
            .flatten()
            .filter(|e| e.path().extension() == Some(OsStr::new("txt")))
            .count();

        assert_eq!(log_count, 10, "exactly 10 *.log files remain");
        assert_eq!(txt_count, 3, "all 3 *.txt files survive");
    }

    #[test]
    fn cleanup_old_logs_below_threshold_is_noop() {
        let tmp = tempdir().expect("tempdir creates");
        for i in 0..3 {
            let p = tmp.path().join(format!("log_{i}.log"));
            fs::File::create(&p).expect("create log");
        }

        cleanup_old_logs(tmp.path(), 10);

        let count = fs::read_dir(tmp.path())
            .expect("read tempdir")
            .flatten()
            .count();
        assert_eq!(count, 3, "no files removed below threshold");
    }
    /// A symlink planted under the old fixed probe name used to be followed
    /// by `File::create`, truncating its target.
    #[cfg(unix)]
    #[test]
    fn write_probe_never_follows_a_planted_symlink() {
        let tmp = tempdir().expect("tempdir creates");
        let logs = tmp.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        let victim = tmp.path().join("victim");
        fs::write(&victim, "keep").unwrap();
        let planted = logs.join(".cognee_write_probe");
        std::os::unix::fs::symlink(&victim, &planted).unwrap();

        let resolved = resolve_logs_dir(&cfg_with_override(Some(logs.clone())));

        assert_eq!(resolved, Some(logs.clone()));
        assert_eq!(
            fs::read_to_string(&victim).unwrap(),
            "keep",
            "victim truncated"
        );
        assert!(
            fs::symlink_metadata(&planted)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let leftovers = fs::read_dir(&logs).unwrap().flatten().count();
        assert_eq!(leftovers, 1, "only the planted link remains");
    }

    #[cfg(unix)]
    #[test]
    fn shared_candidate_requires_own_non_world_writable_dir() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempdir().expect("tempdir creates");

        let missing = tmp.path().join("created");
        assert_eq!(try_shared_candidate(&missing), Some(missing.clone()));

        let group = tmp.path().join("group");
        fs::create_dir(&group).unwrap();
        fs::set_permissions(&group, fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(
            try_shared_candidate(&group),
            Some(group.clone()),
            "0775 is fine"
        );

        let world = tmp.path().join("world");
        fs::create_dir(&world).unwrap();
        fs::set_permissions(&world, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(
            try_shared_candidate(&world),
            None,
            "world-writable is refused"
        );

        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            try_shared_candidate(&link),
            None,
            "a symlinked dir is refused"
        );
    }
}
