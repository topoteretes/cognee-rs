//! Secret redaction helper, shared across cognee crates.
//!
//! Mirrors Python's `redact_secrets`
//! (`cognee/modules/observability/tracing.py`): four regex patterns
//! covering OpenAI-style keys, generic `api_key=`/`api-key=`,
//! `Bearer <token>`, and `password=`. On match we keep the first 6
//! characters of the value and replace the rest with
//! `***REDACTED***` so the original prefix remains visible for
//! debugging.
//!
//! One deliberate divergence (Rust-only hardening): Python's OpenAI-key
//! pattern is `sk-[A-Za-z0-9]{20,}` (topoteretes/cognee@351fc3274
//! `cognee/modules/observability/tracing.py:85`), which misses project and
//! service-account keys (`sk-proj-…`, `sk-svcacct-…`) because they hold `-`
//! and `_`. Ours also accepts `-` and `_` (`sk-[A-Za-z0-9_-]{20,}`). Like
//! Python's, the match stays unanchored, so everything Python redacts is
//! still redacted; the only difference is that such keys now come out masked
//! instead of in clear text (a trailing `-word` glued to a key is masked too).
//!
//! The JSON-walking variant `redact_attributes` lives in
//! `cognee-http-server` because it is specific to the observability
//! HTTP API; that crate is not part of this repository.

use std::borrow::Cow;
use std::sync::OnceLock;

use regex::Regex;

/// Build the four secret patterns. Compilation is wrapped in `OnceLock` so we
/// pay the cost once.
#[allow(
    clippy::expect_used,
    reason = "regex literals are valid at compile time — failure is impossible"
)]
fn patterns() -> &'static [Regex] {
    static SECRET_PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    SECRET_PATTERNS
        .get_or_init(|| {
            vec![
                Regex::new(r"sk-[A-Za-z0-9_-]{20,}")
                    .expect("openai-key pattern compiles (build-time guarantee)"),
                Regex::new(r#"(?i)(api[_-]?key\s*[=:]\s*)['"]?[A-Za-z0-9\-_]{16,}['"]?"#)
                    .expect("api-key pattern compiles (build-time guarantee)"),
                Regex::new(r"(?i)(bearer\s+)[A-Za-z0-9\-_\.]{20,}")
                    .expect("bearer pattern compiles (build-time guarantee)"),
                Regex::new(r#"(?i)(password\s*[=:]\s*)['"]?[^\s'"]{8,}['"]?"#)
                    .expect("password pattern compiles (build-time guarantee)"),
            ]
        })
        .as_slice()
}

/// Replace any secret matches in `value` with the redacted form.
///
/// On a hit we keep the first six characters of the *match* (not of the entire
/// string) and append `***REDACTED***`, e.g.
/// `"sk-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"` → `"sk-AAA***REDACTED***"`.
///
/// Returns `Cow::Borrowed` when nothing matched so the common path is
/// allocation-free.
pub fn redact(value: &str) -> Cow<'_, str> {
    let mut current: Cow<'_, str> = Cow::Borrowed(value);
    for re in patterns() {
        let scratch = current.clone();
        let replaced = re.replace_all(&scratch, |caps: &regex::Captures<'_>| {
            let m = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            let prefix_end = m
                .char_indices()
                .nth(6)
                .map(|(idx, _)| idx)
                .unwrap_or(m.len());
            format!("{}***REDACTED***", &m[..prefix_end])
        });
        match replaced {
            Cow::Borrowed(_) => {
                // No matches in this pass — keep `current` as-is.
            }
            Cow::Owned(s) => {
                current = Cow::Owned(s);
            }
        }
    }
    current
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_openai_key() {
        let out = redact("token=sk-ABCDEFGHIJKLMNOPQRSTUVWXYZ12345");
        assert!(out.contains("***REDACTED***"));
        assert!(!out.contains("ABCDEFGHIJKL"));
        assert!(out.contains("sk-ABC"));
    }

    /// Project and service-account keys hold `-` and `_`; Python's
    /// `sk-[A-Za-z0-9]{20,}` lets them through, ours must not.
    #[test]
    fn redacts_project_and_service_account_keys() {
        for (input, tail, shown) in [
            (
                "key sk-proj-AbCdEf_GhIjKlMnOpQrStUvWx-yz12",
                "AbCdEf_GhIjKlMnOpQrStUvWx-yz12",
                "key sk-pro***REDACTED***",
            ),
            (
                "key sk-svcacct-AbCdEfGhIjKlMnOpQrStUvWx_yz",
                "AbCdEfGhIjKlMnOpQrStUvWx_yz",
                "key sk-svc***REDACTED***",
            ),
            // The shape the Ladybug query span records: a key in a Cypher literal.
            (
                "MATCH (n) WHERE n.name = 'sk-proj-AbCdEfGhIjKlMnOpQrStUvWx' RETURN n",
                "AbCdEfGhIjKlMnOpQrStUvWx",
                "n.name = 'sk-pro***REDACTED***' RETURN n",
            ),
        ] {
            let out = redact(input);
            assert!(out.contains(shown), "{out}");
            assert!(!out.contains(tail), "{out}");
        }
    }

    /// The match stays unanchored, as in Python: a key glued to a word
    /// character before it is still redacted.
    #[test]
    fn redacts_key_after_word_character_like_python() {
        let out = redact("MY_sk-ABCDEFGHIJKLMNOPQRSTUVWX");
        assert!(out.contains("MY_sk-ABC***REDACTED***"), "{out}");
    }

    #[test]
    fn redacts_api_key_assignment() {
        let out = redact("config: api_key=ABCDEFGHIJKLMNOP");
        assert!(out.contains("***REDACTED***"));
        assert!(!out.contains("LMNOP"));
    }

    #[test]
    fn redacts_bearer_token() {
        let out = redact("Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig");
        assert!(out.contains("***REDACTED***"));
        assert!(!out.contains("payload"));
    }

    #[test]
    fn redacts_password_assignment() {
        let out = redact("password=hunter2hunter2");
        assert!(out.contains("***REDACTED***"));
        assert!(!out.contains("hunter2hunter2"));
    }

    #[test]
    fn inert_string_passes_through_borrowed() {
        let s = "this is a normal string with no secrets";
        let out = redact(s);
        assert!(matches!(out, Cow::Borrowed(_)));
        assert_eq!(&*out, s);
    }

    #[test]
    fn multiple_secrets_in_one_string_all_redacted() {
        let out = redact(
            "sk-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA Bearer eyJabc.def.ghi-very-long-jwt-1234567890",
        );
        // Both prefixes still visible, both suffixes redacted.
        assert!(out.contains("sk-AAA***REDACTED***"));
        assert!(out.contains("***REDACTED***"));
    }

    #[test]
    fn pattern_module_loads_without_panic() {
        // Touches the OnceLock initializer — guards against a regex typo
        // landing without a compile-time signal.
        let _ = patterns();
    }
}
