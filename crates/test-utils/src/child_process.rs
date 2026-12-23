//! Run one `#[ignore]`d test of the current test binary in a child process,
//! for a test that needs a second process (a cross-process lock) or a global
//! log subscriber of its own.
//!
//! The parent passes its input through one environment variable, set on the
//! child's command only; the child test returns early when it is not set (a
//! plain `--ignored` run), prints one line starting with [`CHILD_PREFIX`] to
//! report its outcome, and may install [`init_child_log`] so that the parent
//! can read its `warn` log from the same output.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test infrastructure — panics are acceptable"
)]

use std::ffi::OsStr;

/// The prefix of the line a child test reports its outcome on.
pub const CHILD_PREFIX: &str = "CHILD:";

/// Run the ignored test `name` (its full path within the test binary, as
/// `--exact` matches it) in a child process of the current test binary, with
/// `env` set. Panics when the child fails or reports nothing.
///
/// Returns the child's [`CHILD_PREFIX`] line and everything it printed (its
/// log included).
pub fn run_ignored_test(name: &str, env: (&str, &OsStr)) -> (String, String) {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored", "--nocapture"])
        .env(env.0, env.1)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "the child failed: {stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = stdout
        .lines()
        .find(|l| l.starts_with(CHILD_PREFIX))
        .unwrap_or_else(|| panic!("the child printed nothing: {stdout}"))
        .to_string();
    (line, stdout)
}

/// Install a global `warn` subscriber writing to stdout, without colours, so
/// the parent of [`run_ignored_test`] can read the child's log. Only in a
/// child process: it is global, and installed once.
pub fn init_child_log() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stdout)
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .init();
}

/// The lines of `output` that are `warn` log lines containing every one of
/// `needles`.
pub fn warn_lines<'a>(output: &'a str, needles: &[&str]) -> Vec<&'a str> {
    output
        .lines()
        .filter(|l| l.contains("WARN") && needles.iter().all(|n| l.contains(n)))
        .collect()
}
