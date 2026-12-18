//! The one process-wide ONNX Runtime [`Environment`] shared by every `ort`
//! consumer in a cognee binary.
//!
//! Since `ort` 2.0.0-rc.14 every session is built from an explicit
//! `Environment` (`Session::builder(&environment)`), and a process may create
//! exactly one: `ort` records the first one in a `OnceLock` that is never
//! reset, so once it is dropped, every later `ort::init().build()` fails with
//! "only one environment is allowed per process". `ort` offers no public way to
//! get at an environment someone else created, so two consumers in one binary
//! (cognee's ONNX embedding engine and a GLiNER entity extractor, say) cannot
//! each create their own: whichever comes second fails.
//!
//! [`ort_environment`] is the single owner. It creates the environment on first
//! use and keeps it in a `static` for the life of the process, so engines can
//! be created and dropped freely (tests, a config change that rebuilds one)
//! and ONNX Runtime is never torn down underneath a live session, nor at exit.
//! Every `ort` consumer in a cognee binary must build its sessions from it and
//! never call `ort::init().build()` (or rc.13's `ort::init().commit()`)
//! itself.
//!
//! This crate depends only on `ort`, so a consumer that does not otherwise
//! need `cognee-embedding` can share the environment without it.
#![forbid(unsafe_code)]

use std::sync::Mutex;

pub use ort::environment::Environment;

/// Returns the process-wide ONNX Runtime [`Environment`], creating it on first
/// use. Every call returns a handle to the same environment.
///
/// # Errors
/// Returns the [`ort::Error`] from `ort::init().build()` if ONNX Runtime cannot
/// create the environment, or if something else in the process already
/// created one without going through this function. A failed creation is not
/// cached; the next call tries again.
pub fn ort_environment() -> ort::Result<Environment> {
    static ENVIRONMENT: Mutex<Option<Environment>> = Mutex::new(None);

    #[allow(clippy::unwrap_used, reason = "lock poison is unrecoverable")]
    let mut slot = ENVIRONMENT.lock().unwrap(); // lock poison is unrecoverable
    if let Some(environment) = slot.as_ref() {
        return Ok(environment.clone());
    }
    let environment = ort::init().build()?;
    *slot = Some(environment.clone());
    Ok(environment)
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use ort::AsPointer;

    #[test]
    fn every_call_returns_the_one_environment() {
        let first = ort_environment().expect("first call creates the environment");
        let first_ptr = first.ptr();
        drop(first);
        // The slot keeps the environment alive after the caller's handle is
        // dropped, so later calls get the same one instead of hitting ort's
        // one-environment-per-process error.
        let second = ort_environment().expect("second call reuses it");
        let third = ort_environment().expect("third call reuses it");
        assert_eq!(second.ptr(), first_ptr);
        assert_eq!(third.ptr(), first_ptr);
        assert!(
            ort::init().build().is_err(),
            "ort allows one environment per process, so a direct build must fail"
        );
    }
}
