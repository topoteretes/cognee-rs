//! How strictly cognify applies an ontology: Python's `ONTOLOGY_MODE`
//! (`cognee/modules/ontology/ontology_env_config.py`).

use std::fmt;

use tracing::warn;

use crate::error::{OntologyError, OntologyResult};
use crate::traits::OntologyResolver;

/// Python's `EmptyOntologyInStrictModeError` message.
pub const EMPTY_ONTOLOGY_IN_STRICT_MODE_MESSAGE: &str = "ONTOLOGY_MODE=strict requires an \
     ontology with at least one class or individual, but the configured ontology is empty \
     (often a mistyped ONTOLOGY_FILE_PATH). Strict mode would drop every extracted entity, so \
     the run is refused instead.";

/// How an ontology shapes the extracted graph.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum OntologyMode {
    /// Enrich only (the default): matched entities are canonicalized and get
    /// their ontology subgraph; nothing is removed.
    #[default]
    Annotate,
    /// Also drop every extracted entity the ontology does not ground — no
    /// class match for its type and no individual match for its name — with
    /// its edges.
    Strict,
}

impl OntologyMode {
    /// The setting's value: `annotate` or `strict`.
    pub fn as_str(self) -> &'static str {
        match self {
            OntologyMode::Annotate => "annotate",
            OntologyMode::Strict => "strict",
        }
    }

    /// Whether this is [`OntologyMode::Strict`].
    pub fn is_strict(self) -> bool {
        self == OntologyMode::Strict
    }

    /// The mode a setting names, trimmed and case-insensitive. An unknown
    /// value never fails a run: it warns and falls back to `annotate`
    /// (Python's `normalize_ontology_mode`).
    pub fn parse_lenient(value: &str) -> Self {
        match value.trim().to_lowercase().as_str() {
            "annotate" => OntologyMode::Annotate,
            "strict" => OntologyMode::Strict,
            _ => {
                // The setting is read on every run: warn once per value, not
                // per run.
                static WARNED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
                // lock poison is unrecoverable
                let mut warned = WARNED
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !warned.iter().any(|seen| seen == value) {
                    warned.push(value.to_string());
                    warn!(
                        "Unknown ONTOLOGY_MODE={value:?} — falling back to \"annotate\". \
                         Valid values: annotate, strict"
                    );
                }
                OntologyMode::Annotate
            }
        }
    }
}

impl fmt::Display for OntologyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Refuse strict mode over a resolver that holds no ontology entries at all
/// (Python's `ensure_ontology_usable_in_strict_mode`).
///
/// An empty lookup — typically a mistyped file path, which loading only warns
/// about — is indistinguishable from "the ontology rejected everything" once
/// matching starts, so strict mode would silently drop the whole graph. A
/// resolver that does not report its lookup ([`OntologyResolver::lookup_is_empty`]
/// is `None`, e.g. the no-op resolver or a custom one) is not checked.
///
/// # Errors
///
/// [`OntologyError::EmptyInStrictMode`] when the resolver's lookup is empty.
pub fn ensure_ontology_usable_in_strict_mode(
    resolver: &dyn OntologyResolver,
) -> OntologyResult<()> {
    if resolver.lookup_is_empty() == Some(true) {
        return Err(OntologyError::EmptyInStrictMode(
            EMPTY_ONTOLOGY_IN_STRICT_MODE_MESSAGE.to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use super::*;
    use crate::{NoOpOntologyResolver, OntologyFileInput, RdfLibOntologyResolver};

    #[test]
    fn modes_parse_leniently() {
        assert_eq!(OntologyMode::parse_lenient("strict"), OntologyMode::Strict);
        assert_eq!(
            OntologyMode::parse_lenient(" STRICT "),
            OntologyMode::Strict
        );
        assert_eq!(
            OntologyMode::parse_lenient("annotate"),
            OntologyMode::Annotate
        );
        assert_eq!(
            OntologyMode::parse_lenient("strickt"),
            OntologyMode::Annotate
        );
        assert_eq!(OntologyMode::parse_lenient(""), OntologyMode::Annotate);
        assert_eq!(OntologyMode::default(), OntologyMode::Annotate);
    }

    #[test]
    fn an_empty_lookup_is_refused_in_strict_mode() {
        // A path that does not exist: loaded, nothing in the lookup.
        let missing = RdfLibOntologyResolver::new(OntologyFileInput::from("no-such-file.owl"))
            .expect("a missing file is skipped");
        let err = ensure_ontology_usable_in_strict_mode(&missing).unwrap_err();
        assert!(matches!(err, OntologyError::EmptyInStrictMode(_)));
        assert_eq!(err.to_string(), EMPTY_ONTOLOGY_IN_STRICT_MODE_MESSAGE);

        let loaded =
            RdfLibOntologyResolver::new(OntologyFileInput::Reader(Box::new(std::io::Cursor::new(
                b"<http://e/Car> a <http://www.w3.org/2002/07/owl#Class> .".to_vec(),
            ))))
            .unwrap();
        ensure_ontology_usable_in_strict_mode(&loaded).unwrap();
        // No ontology configured at all: Python takes the plain path.
        ensure_ontology_usable_in_strict_mode(&NoOpOntologyResolver::new()).unwrap();
    }
}
