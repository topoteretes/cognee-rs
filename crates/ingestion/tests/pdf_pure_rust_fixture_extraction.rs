#![cfg(feature = "pdf-pure-rust")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! The `pdf-pure-rust` half of [`pdf_fixture_extraction`], over the same PDF
//! and the same copies of it encrypted with an empty user password, plus a copy
//! that needs a real user password and must be rejected.
//!
//! It exists because `pdf-pure-rust` is what a container build wants — no
//! native library and no runtime download — and it is what the Python, TS and
//! Java bindings already ship, so it should not be the one backend that nothing
//! ever reads a real PDF with.
//!
//! # ⚠️ A `--workspace` run does NOT exercise the pure backend
//!
//! It would be easy to assume otherwise, so: `pdf-pure-rust` *is* enabled in a
//! workspace build. `cognee-ingestion` declares `default = []`, but the
//! `python` crate is a root workspace member and ships `pdf-pure-rust` in its
//! defaults, so unification turns it on for every `--workspace` command
//! (VERIFIED with `cargo metadata`: both PDF features resolve on).
//!
//! But `loaders::pdf` gives pdfium priority whenever both are compiled in, so
//! in that configuration this test asserts the *pdfium* output and
//! `pdf-extract` is never called. Worse, `loaders::pdf::pure_rust` is itself
//! `cfg(not(feature = "pdf-pdfium"))`, so a root `cargo check --all-targets`
//! does not even type-check it.
//!
//! Exercising this backend therefore requires a dedicated
//! `--no-default-features --features pdf-pure-rust` invocation. `check_all.sh`
//! and `ci.yml` run one; without it this file, and
//! `sample.expected.pure-rust.txt`, would be decoration.
//!
//! # Why this file is not `not(feature = "pdf-pdfium")`
//!
//! That would have been the natural gate — `loaders::pdf` compiles the pure
//! backend only when pdfium is absent — but `required-features` cannot express
//! a negation, so under `--features pdf-pdfium,pdf-pure-rust` the target would
//! still build and yield zero tests: the precise hole this file's `[[test]]`
//! entry exists to close. So it stays compiled in both cases and asserts the
//! *selection rule* instead, which nothing else covers: with both features on,
//! `loaders::pdf` documents that pdfium takes priority, and this pins it.
//!
//! # Why the backends have separate expected files
//!
//! `loaders::pdf` used to document the two as producing identical output. They
//! do not: over `fixtures/pdf/sample.pdf`, `pdf-extract` emits two blank lines
//! at the head of every page's text and separates lines with `\n`, where PDFium
//! emits neither the blank lines nor `\n` (it uses `\r\n`). The two expected
//! files record that measured difference rather than a claim, and the
//! divergence is now described where it matters, in the `loaders::pdf` docs.
//!
//! The difference is **by design** (SDK-667): PDF extraction guarantees only
//! structural (page-envelope) parity, across backends and with Python, so the
//! two expected files are meant to differ. Do not merge them, and do not add
//! whitespace normalisation to the loader to make them agree.
#![allow(
    clippy::disallowed_methods,
    reason = "tests drive configuration through the process env"
)]

use cognee_ingestion::loaders::{DocumentLoader, LoaderError, LoaderOutput, pdf::PdfLoader};
use encrypted::ENCRYPTED_EMPTY_USER_PASSWORD;
use support::{ENCRYPT_NULL_TEXT, document, encrypt_null_pdf};

/// The same fixture the PDFium test reads. See `fixtures/pdf/README.md`.
const SAMPLE_PDF: &[u8] = include_bytes!("fixtures/pdf/sample.pdf");

#[path = "fixtures/pdf/encrypted.rs"]
mod encrypted;

#[path = "fixtures/pdf/support.rs"]
#[allow(
    dead_code,
    reason = "shared with pdf_fixture_extraction.rs, which uses all of it"
)]
mod support;

const EXPECTED_PURE_RUST: &str = include_str!("fixtures/pdf/sample.expected.pure-rust.txt");
const EXPECTED_PDFIUM: &str = include_str!("fixtures/pdf/sample.expected.txt");

/// See the identically named constant in `pdf_fixture_extraction.rs`.
const LIBRARY_UNOBTAINABLE: &str = "Failed to obtain the PDFium library";

/// See the note on `pdf_fixture_extraction::normalise`: PDFium reports
/// intra-page line breaks as `\r\n`, and the fixtures are stored LF-only.
fn normalise(s: &str) -> String {
    s.replace("\r\n", "\n")
}

/// Duplicated from `pdf_fixture_extraction.rs` — integration tests are separate
/// crates, so there is nothing to share short of a `mod common` file, which for
/// four lines would cost more than it saves. See that copy for the reasoning.
fn in_ci() -> bool {
    match std::env::var("CI") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "" | "0" | "false"),
        Err(_) => false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extracts_text_from_a_real_pdf() {
    let _ =
        assert_extracts_the_sample_text("extracts_text_from_a_real_pdf", "sample.pdf", SAMPLE_PDF)
            .await;
}

/// `sample.pdf` encrypted with the user password `secret`, which this loader
/// has no way to supply.
const ENCRYPTED_USER_PASSWORD: &[u8] =
    include_bytes!("fixtures/pdf/sample.encrypted-user-password-rc4-128.pdf");

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extracts_text_from_a_pdf_encrypted_with_an_empty_user_password() {
    for (name, bytes) in ENCRYPTED_EMPTY_USER_PASSWORD {
        // The same pages as `sample.pdf`, so the same expected text: a reader
        // that opens the file at all must not see different content in it.
        let checked = assert_extracts_the_sample_text(
            "extracts_text_from_a_pdf_encrypted_with_an_empty_user_password",
            name,
            bytes,
        )
        .await;
        if !checked {
            // Skipped: libpdfium is unobtainable, and that is the cause for
            // every fixture, so one notice is enough.
            break;
        }
    }
}

/// A file that needs a real user password must fail, not extract to empty
/// text or to ciphertext. `lopdf` 0.42 only logs a warning when the empty
/// password does not authenticate and carries on loading; the error comes from
/// `pdf-extract`'s own `decrypt("")`. Pinned so that a dependency bump which
/// loses that error cannot turn these files back into silent empty documents.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_a_pdf_that_needs_a_user_password() {
    const TEST: &str = "rejects_a_pdf_that_needs_a_user_password";
    const NAME: &str = "sample.encrypted-user-password-rc4-128.pdf";
    let result = extract(NAME, ENCRYPTED_USER_PASSWORD).await;
    if skipped_for_missing_pdfium(TEST, &result) {
        return;
    }
    match result {
        Err(LoaderError::ExtractionFailed(_)) => {}
        other => panic!("{NAME}: expected ExtractionFailed, got {other:?}"),
    }
}

async fn extract(name: &str, bytes: &[u8]) -> Result<LoaderOutput, LoaderError> {
    PdfLoader.extract(bytes, &document(name)).await
}

/// `lopdf` loads none of the objects of a file with any trailer `/Encrypt`
/// it cannot authenticate, even `null`, which means no encryption. The pure
/// backend ignores such an entry and parses again; PDFium reads it directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extracts_text_from_a_pdf_whose_encrypt_entry_is_null() {
    const TEST: &str = "extracts_text_from_a_pdf_whose_encrypt_entry_is_null";
    let result = extract("encrypt-null.pdf", &encrypt_null_pdf()).await;
    if skipped_for_missing_pdfium(TEST, &result) {
        return;
    }
    match result {
        Ok(LoaderOutput::Text(text)) => assert!(text.contains(ENCRYPT_NULL_TEXT), "{text:?}"),
        other => panic!("an /Encrypt null file is not encrypted: {other:?}"),
    }
}

/// With both features on, the loader binds PDFium, which has to be resolved
/// at runtime and can legitimately be unobtainable. Returns `true` (after
/// printing a notice naming `test`) when that is why `result` failed. See the
/// skip note in `pdf_fixture_extraction.rs` for why this is kept this narrow.
fn skipped_for_missing_pdfium<T>(test: &str, result: &Result<T, LoaderError>) -> bool {
    let Err(e) = result else { return false };
    if !cfg!(feature = "pdf-pdfium") || !e.to_string().contains(LIBRARY_UNOBTAINABLE) {
        return false;
    }
    // As in `pdf_fixture_extraction.rs`: a skip is invisible in a passing
    // test, so CI must not be allowed to go green having never pinned the
    // selection rule below.
    assert!(
        !in_ci(),
        "{test}: libpdfium could not be obtained, so the pdfium-priority rule was never \
         checked — and a CI lane must not report green on that. Provision the library and \
         set PDFIUM_LIB_PATH. Cause: {e}"
    );
    eprintln!(
        "SKIP {test}: both PDF backends are enabled, so the loader selected PDFium, and \
         libpdfium could not be obtained on this machine. Set PDFIUM_LIB_PATH to an \
         existing libpdfium shared library to run it. Cause: {e}"
    );
    true
}

/// Extracts `bytes` with [`PdfLoader`] and asserts the output is the expected
/// text of `sample.pdf` for whichever backend the loader selects. Returns
/// `false` if the check was skipped because PDFium is unobtainable.
async fn assert_extracts_the_sample_text(test: &str, name: &str, bytes: &[u8]) -> bool {
    let result = extract(name, bytes).await;
    if skipped_for_missing_pdfium(test, &result) {
        return false;
    }

    let output = result.unwrap_or_else(|e| panic!("{name}: extraction must succeed: {e}"));
    let LoaderOutput::Text(text) = output else {
        panic!("{name}: the PDF loader must yield text, got {output:?}");
    };

    // `loaders::pdf` documents that pdfium wins when both features are on.
    // Asserting the pdfium output here is what holds it to that.
    let (expected, fixture) = if cfg!(feature = "pdf-pdfium") {
        (EXPECTED_PDFIUM, "fixtures/pdf/sample.expected.txt")
    } else {
        // The other half of the MEASURED claim in the `loaders::pdf` docs, and
        // the half `normalise` would otherwise erase: `pdf-extract` uses LF
        // where PDFium uses CRLF. Pinned here so the documented divergence
        // cannot rot in either direction.
        assert!(
            !text.contains('\r'),
            "{name}: pdf-extract is documented to emit LF within a page; if that changed, \
             update the `loaders::pdf` module docs and both expected files. Got: {text:?}"
        );
        (
            EXPECTED_PURE_RUST,
            "fixtures/pdf/sample.expected.pure-rust.txt",
        )
    };

    assert_eq!(
        normalise(&text),
        normalise(expected),
        "{name}: extracted text does not match {fixture}"
    );
    true
}
