//! A collection's stored vector length, and the error for a vector of
//! another length.
//!
//! Port of Python's `CollectionVectorLengthMismatchError`
//! (`cognee/infrastructure/databases/vector/exceptions/exceptions.py`). A
//! collection keeps the length it was created with; a write or a query whose
//! vectors have another length is refused with it, and the HTTP layer answers
//! 409 with [`CollectionVectorLengthMismatch::remediation`].
//!
//! The stores report it as [`VectorDBError::DimensionMismatch`], which stays
//! the carrier; [`VectorDBError::collection_length_mismatch`] reads it back.
//!
//! It also holds the `VECTOR_COLLECTION_DIMENSIONS` setting (port of
//! Python's `collection_vector_length.py`): [`CollectionDimensions`] names
//! the collections that keep only the first numbers of each vector, made unit
//! length again ([`shorten_vector`]). Every text is still embedded once, at
//! the embedding model's length; a query is cut the same way for each
//! collection it searches. That is only right for an embedding model trained
//! so that the first numbers of a vector carry its meaning on their own
//! (Matryoshka representation learning).
//!
//! A vector store that does not apply the setting refuses to start while it
//! is set ([`require_collection_lengths_apply`]).

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde_json::Value;
use thiserror::Error;

use crate::{VectorDBError, VectorDBResult};

/// A collection holds vectors of another length than the one it is asked to
/// take now (Python's `CollectionVectorLengthMismatchError`, HTTP 409).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "Collection '{collection}' holds vectors of {stored} numbers, but it is set to take \
     {configured} (its VECTOR_COLLECTION_DIMENSIONS entry, or the embedding model's length \
     when it has none). A collection keeps the length it was created with."
)]
pub struct CollectionVectorLengthMismatch {
    /// The collection's name (`<Class>_<field>`, such as `Entity_name`).
    pub collection: String,
    /// The length of the vectors the collection holds.
    pub stored: usize,
    /// The length of the vectors it was asked to take: a query's or a
    /// written point's.
    pub configured: usize,
}

impl CollectionVectorLengthMismatch {
    /// Python's error name, as the HTTP layer tags the message with it.
    pub const NAME: &'static str = "CollectionVectorLengthMismatchError";

    /// Python's HTTP status for it (`409 Conflict`).
    pub const STATUS_CODE: u16 = 409;

    /// What the caller can do about it.
    ///
    /// Python names `reembed_dataset` here; until it is ported (SDK-2172)
    /// this asks for the dataset to be deleted and rebuilt instead. Only
    /// LanceDB and pgvector take `VECTOR_COLLECTION_DIMENSIONS` (the other
    /// stores refuse it at start-up), so the remediation says so and also
    /// offers setting the embedding model back, which works on every store.
    pub fn remediation(&self) -> String {
        format!(
            "Set '{}' back to {} in VECTOR_COLLECTION_DIMENSIONS (or remove the entry, if that \
             is the model's length; LanceDB and pgvector only), or set the embedding model back \
             to the one that built the collection, or delete and rebuild the dataset at the \
             lengths now set.",
            self.collection, self.stored
        )
    }

    /// The error as Python's `str(CogneeApiError)` renders it:
    /// `"<NAME>: <message> (Status code: 409) Fix: <remediation>"`. The
    /// `" Fix: "` marker is Python's `REMEDIATION_MARKER`, which clients look
    /// for to split the remediation off.
    pub fn python_str(&self) -> String {
        format!(
            "{}: {} (Status code: {}) Fix: {}",
            Self::NAME,
            self,
            Self::STATUS_CODE,
            self.remediation()
        )
    }
}

impl VectorDBError {
    /// The [`CollectionVectorLengthMismatch`] this error reports, if it is
    /// one: a [`VectorDBError::DimensionMismatch`], whose `expected` is the
    /// stored length and `actual` the length it was asked to take.
    pub fn collection_length_mismatch(&self) -> Option<CollectionVectorLengthMismatch> {
        match self {
            VectorDBError::DimensionMismatch {
                collection,
                expected,
                actual,
            } => Some(CollectionVectorLengthMismatch {
                collection: collection.clone(),
                stored: *expected,
                configured: *actual,
            }),
            _ => None,
        }
    }
}

/// `VECTOR_COLLECTION_DIMENSIONS` cannot be applied as it is set (Python's
/// `CollectionVectorLengthSettingError`). Refused when a vector engine is
/// built, before any store is reached.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CollectionDimensionsError {
    /// The setting is not a JSON object.
    #[error(
        "VECTOR_COLLECTION_DIMENSIONS must be a JSON object from collection names to vector \
         lengths, not {raw}."
    )]
    NotAnObject {
        /// The value as it was given.
        raw: String,
    },
    /// An entry's name cannot be a collection's.
    #[error(
        "VECTOR_COLLECTION_DIMENSIONS names '{collection}', which is not a collection name \
         (<Class>_<field>)."
    )]
    NotACollectionName {
        /// The name as it was given.
        collection: String,
    },
    /// An entry's length is not a whole number.
    #[error(
        "VECTOR_COLLECTION_DIMENSIONS sets '{collection}' to {value}, which is not a whole \
         number."
    )]
    NotANumber {
        /// The collection's name.
        collection: String,
        /// The value as it was given.
        value: String,
    },
    /// An entry's length is below 1.
    #[error(
        "VECTOR_COLLECTION_DIMENSIONS sets '{collection}' to {length}; a vector length is at \
         least 1."
    )]
    TooShort {
        /// The collection's name.
        collection: String,
        /// The length it was set to.
        length: i64,
    },
    /// The vector store cannot apply the setting.
    #[error(
        "VECTOR_COLLECTION_DIMENSIONS is set, but the '{provider}' vector store does not \
         support shorter vectors per collection; only LanceDB and pgvector do."
    )]
    UnsupportedStore {
        /// The vector store's provider id.
        provider: String,
    },
    /// An entry is longer than the embedding model's vectors.
    #[error(
        "VECTOR_COLLECTION_DIMENSIONS sets '{collection}' to {length}, longer than the \
         embedding model's {model}."
    )]
    LongerThanModel {
        /// The collection's name.
        collection: String,
        /// The length it was set to.
        length: usize,
        /// The embedding model's length.
        model: usize,
    },
}

impl CollectionDimensionsError {
    /// Python's error name.
    pub const NAME: &'static str = "CollectionVectorLengthSettingError";

    /// What the operator can do about it (Python's remediation).
    pub fn remediation(&self) -> &'static str {
        "Correct VECTOR_COLLECTION_DIMENSIONS: a JSON object from collection names \
         (<Class>_<field>, such as \"Entity_name\") to a vector length between 1 and the \
         embedding model's length, on the LanceDB or pgvector vector store."
    }

    /// The message, Python's error name and the remediation in one line, as
    /// a configuration error carries them; the remediation follows Python's
    /// `REMEDIATION_MARKER` (`" Fix: "`), as in `str()` of a cognee error.
    pub fn full_message(&self) -> String {
        format!("{self} [{}] Fix: {}", Self::NAME, self.remediation())
    }
}

/// Whether `name` can be a collection's (`<Class>_<field>`): Python's
/// `[A-Za-z_][A-Za-z0-9_]*_[A-Za-z0-9_]+`, matched against the whole name.
fn is_collection_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let starts_well = bytes
        .first()
        .is_some_and(|first| first.is_ascii_alphabetic() || *first == b'_');
    // An underscore after the first character, with at least one character
    // after it, separates the class from the field.
    starts_well
        && bytes.len() >= 3
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        && bytes[1..bytes.len() - 1].contains(&b'_')
}

/// An entry's length from JSON: a whole number, given as a number (`8` or
/// `8.0`) or as a string of an integer (`"8"`, surrounding whitespace
/// ignored). Close to pydantic's lax `int`, but stricter: the string `"8.0"`
/// and the booleans, which pydantic takes, are refused here.
fn length_of(collection: &str, value: &Value) -> Result<usize, CollectionDimensionsError> {
    let not_a_number = || CollectionDimensionsError::NotANumber {
        collection: collection.to_string(),
        value: value.to_string(),
    };
    let whole: i64 = match value {
        Value::Number(number) => {
            if let Some(n) = number.as_i64() {
                n
            } else if number.as_u64().is_some() {
                // Above i64::MAX: far longer than any model, refused later.
                i64::MAX
            } else {
                match number.as_f64() {
                    // `as` saturates, so a huge float stays out of range
                    // rather than wrapping.
                    Some(f) if f.is_finite() && f.fract() == 0.0 => f as i64,
                    _ => return Err(not_a_number()),
                }
            }
        }
        Value::String(text) => text.trim().parse::<i64>().map_err(|_| not_a_number())?,
        _ => return Err(not_a_number()),
    };
    if whole < 1 {
        return Err(CollectionDimensionsError::TooShort {
            collection: collection.to_string(),
            length: whole,
        });
    }
    Ok(usize::try_from(whole).unwrap_or(usize::MAX))
}

/// `VECTOR_COLLECTION_DIMENSIONS`: the collections that keep only the first
/// numbers of each vector, by name, with their lengths. Empty (the default):
/// every collection keeps the embedding model's length.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollectionDimensions(BTreeMap<String, usize>);

impl CollectionDimensions {
    /// The setting from its JSON form: an object from collection names to
    /// lengths, or a string holding one (as the env var does). `null` and a
    /// blank string (an unset env var) are the empty setting. Every name must
    /// be a collection's and every length at least 1 (Python's
    /// `check_collection_dimensions_setting`).
    pub fn from_json(value: &Value) -> Result<Self, CollectionDimensionsError> {
        match value {
            Value::Null => Ok(Self::default()),
            Value::String(text) if text.trim().is_empty() => Ok(Self::default()),
            Value::Object(entries) => Self::from_entries(entries.iter()),
            Value::String(text) => match serde_json::from_str::<Value>(text) {
                Ok(Value::Object(entries)) => Self::from_entries(entries.iter()),
                _ => Err(CollectionDimensionsError::NotAnObject { raw: text.clone() }),
            },
            other => Err(CollectionDimensionsError::NotAnObject {
                raw: other.to_string(),
            }),
        }
    }

    fn from_entries<'a>(
        entries: impl Iterator<Item = (&'a String, &'a Value)>,
    ) -> Result<Self, CollectionDimensionsError> {
        let mut lengths = BTreeMap::new();
        for (name, value) in entries {
            if !is_collection_name(name) {
                return Err(CollectionDimensionsError::NotACollectionName {
                    collection: name.clone(),
                });
            }
            lengths.insert(name.clone(), length_of(name, value)?);
        }
        Ok(Self(lengths))
    }

    /// The setting from `(name, length)` pairs, checked as
    /// [`Self::from_json`] checks them.
    pub fn from_lengths<S: Into<String>>(
        lengths: impl IntoIterator<Item = (S, usize)>,
    ) -> Result<Self, CollectionDimensionsError> {
        let entries: serde_json::Map<String, Value> = lengths
            .into_iter()
            .map(|(name, length)| (name.into(), Value::from(length)))
            .collect();
        Self::from_entries(entries.iter())
    }

    /// Whether no collection is named: every collection keeps the model's
    /// length.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The length the setting gives `collection`, if it names it.
    pub fn get(&self, collection: &str) -> Option<usize> {
        self.0.get(collection).copied()
    }

    /// The named collections and their lengths, by name.
    pub fn iter(&self) -> impl Iterator<Item = (&str, usize)> {
        self.0.iter().map(|(name, length)| (name.as_str(), *length))
    }

    /// Refuse an entry longer than the embedding model's `model_length`.
    pub fn require_fits_model(&self, model_length: usize) -> Result<(), CollectionDimensionsError> {
        match self.0.iter().find(|(_, length)| **length > model_length) {
            Some((collection, length)) => Err(CollectionDimensionsError::LongerThanModel {
                collection: collection.clone(),
                length: *length,
                model: model_length,
            }),
            None => Ok(()),
        }
    }

    /// The length of `collection`'s vectors: its entry, else the model's
    /// (Python's `collection_vector_length`).
    pub fn length_for(&self, collection: &str, model_length: usize) -> usize {
        self.get(collection).unwrap_or(model_length)
    }

    /// The collection's length (Python's `require_collection_length`); a
    /// [`VectorDBError::DimensionMismatch`] (`expected` = `stored`, `actual`
    /// = the length set now) when the stored collection has another one.
    pub fn require_length(
        &self,
        collection: &str,
        stored: usize,
        model_length: usize,
    ) -> VectorDBResult<usize> {
        let expected = self.length_for(collection, model_length);
        if stored != expected {
            return Err(VectorDBError::DimensionMismatch {
                collection: collection.to_string(),
                expected: stored,
                actual: expected,
            });
        }
        Ok(expected)
    }

    /// A query vector of the model's length, cut for a stored collection of
    /// `stored` numbers (Python's `query_for_collection`). Refused with
    /// [`VectorDBError::DimensionMismatch`] when the collection is set to
    /// another length than it holds.
    pub fn query_for<'a>(
        &self,
        collection: &str,
        query: &'a [f32],
        stored: usize,
    ) -> VectorDBResult<Cow<'a, [f32]>> {
        self.require_length(collection, stored, query.len())?;
        shorten_vector(query, stored).map_err(|e| VectorDBError::StorageError(e.to_string()))
    }
}

/// Refuse to build a vector engine that cannot apply `lengths` as they are
/// set (Python's `require_collection_lengths_apply`). `supported` says
/// whether the store applies the setting; `model_length` gives the embedding
/// model's length and is only called when the setting names a collection.
pub fn require_collection_lengths_apply(
    lengths: &CollectionDimensions,
    provider: &str,
    supported: bool,
    model_length: impl FnOnce() -> usize,
) -> Result<(), CollectionDimensionsError> {
    if lengths.is_empty() {
        return Ok(());
    }
    if !supported {
        return Err(CollectionDimensionsError::UnsupportedStore {
            provider: provider.to_string(),
        });
    }
    lengths.require_fits_model(model_length())
}

/// Why a vector cannot be cut ([`shorten_vector`]).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ShortenError {
    /// The vector is shorter than the wanted length.
    #[error("A vector of {numbers} numbers cannot be cut to {length}.")]
    TooShort {
        /// The vector's length.
        numbers: usize,
        /// The wanted length.
        length: usize,
    },
    /// The kept numbers are all zero, or not finite.
    #[error("The first {length} numbers of a vector cannot be made unit length.")]
    NotNormalizable {
        /// The wanted length.
        length: usize,
    },
}

/// The first `length` numbers of `vector`, made unit length again (the norm
/// is computed in `f64`). A vector that already has that length is returned
/// unchanged.
pub fn shorten_vector(vector: &[f32], length: usize) -> Result<Cow<'_, [f32]>, ShortenError> {
    if vector.len() == length {
        return Ok(Cow::Borrowed(vector));
    }
    let Some(head) = vector.get(..length) else {
        return Err(ShortenError::TooShort {
            numbers: vector.len(),
            length,
        });
    };
    let norm = head
        .iter()
        .map(|value| f64::from(*value) * f64::from(*value))
        .sum::<f64>()
        .sqrt();
    if !norm.is_finite() || norm == 0.0 {
        return Err(ShortenError::NotNormalizable { length });
    }
    Ok(Cow::Owned(
        head.iter()
            .map(|value| (f64::from(*value) / norm) as f32)
            .collect(),
    ))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use serde_json::json;

    fn lengths(value: Value) -> CollectionDimensions {
        CollectionDimensions::from_json(&value).expect("a valid setting")
    }

    fn refused(value: Value) -> CollectionDimensionsError {
        CollectionDimensions::from_json(&value).expect_err("an invalid setting")
    }

    #[test]
    fn the_setting_is_empty_by_default() {
        let empty = CollectionDimensions::default();
        assert!(empty.is_empty());
        assert_eq!(empty.length_for("Entity_name", 1024), 1024);
        assert_eq!(lengths(Value::Null), empty);
        assert_eq!(lengths(json!({})), empty);
        assert_eq!(lengths(json!(" ")), empty);
    }

    #[test]
    fn the_setting_is_read_from_json() {
        for value in [
            json!({"Entity_name": 512, "EntityType_name": 256}),
            json!(r#"{"Entity_name": 512, "EntityType_name": 256}"#),
        ] {
            let set = lengths(value);
            assert_eq!(set.length_for("Entity_name", 1024), 512);
            assert_eq!(set.length_for("EntityType_name", 1024), 256);
            assert_eq!(set.length_for("DocumentChunk_text", 1024), 1024);
            assert_eq!(
                set.iter().collect::<Vec<_>>(),
                [("EntityType_name", 256), ("Entity_name", 512)]
            );
        }
        // A whole float, or a string of an integer (narrower than pydantic's
        // lax int, which also takes "8.0" and booleans).
        assert_eq!(
            lengths(json!({"Entity_name": 8.0, "EntityType_name": " 4 "})),
            CollectionDimensions::from_lengths([("Entity_name", 8), ("EntityType_name", 4)])
                .expect("valid")
        );
    }

    #[test]
    fn collection_names_follow_class_underscore_field() {
        for name in ["Entity_name", "_Person_name", "DocumentChunk_text", "a__"] {
            assert!(is_collection_name(name), "{name} names a collection");
        }
        for name in [
            "Entity",
            "Entity name",
            "_name",
            "",
            "1Entity_name",
            "Entity_",
            "É_name",
        ] {
            assert!(!is_collection_name(name), "{name} names no collection");
        }
    }

    #[test]
    fn a_name_or_length_that_cannot_be_right_is_refused() {
        for name in ["Entity", "Entity name", "_name"] {
            let error = refused(json!({ name: 512 }));
            assert_eq!(
                error,
                CollectionDimensionsError::NotACollectionName {
                    collection: name.to_string()
                }
            );
            assert!(
                error.to_string().contains("not a collection name"),
                "{error}"
            );
        }
        for length in [0, -4] {
            let error = refused(json!({ "Entity_name": length }));
            assert_eq!(
                error.to_string(),
                format!(
                    "VECTOR_COLLECTION_DIMENSIONS sets 'Entity_name' to {length}; a vector \
                     length is at least 1."
                )
            );
        }
        assert!(matches!(
            refused(json!({"Entity_name": "eight"})),
            CollectionDimensionsError::NotANumber { .. }
        ));
        assert!(matches!(
            refused(json!({"Entity_name": 1.5})),
            CollectionDimensionsError::NotANumber { .. }
        ));
        // Stricter than pydantic's lax int, on purpose.
        for value in [json!("8.0"), json!(true)] {
            assert!(
                matches!(
                    refused(json!({ "Entity_name": value })),
                    CollectionDimensionsError::NotANumber { .. }
                ),
                "{value} is refused"
            );
        }
    }

    #[test]
    fn a_value_that_is_not_an_object_is_refused() {
        for value in [json!("not json"), json!("[1, 2]"), json!([1]), json!(7)] {
            assert!(
                matches!(
                    refused(value.clone()),
                    CollectionDimensionsError::NotAnObject { .. }
                ),
                "{value} is refused"
            );
        }
    }

    #[test]
    fn the_setting_error_carries_pythons_name_and_remediation() {
        let error = refused(json!({"Entity": 1}));
        assert_eq!(
            CollectionDimensionsError::NAME,
            "CollectionVectorLengthSettingError"
        );
        assert_eq!(
            error.remediation(),
            "Correct VECTOR_COLLECTION_DIMENSIONS: a JSON object from collection names \
             (<Class>_<field>, such as \"Entity_name\") to a vector length between 1 and the \
             embedding model's length, on the LanceDB or pgvector vector store."
        );
        assert_eq!(
            error.full_message(),
            format!(
                "{error} [CollectionVectorLengthSettingError] Fix: {}",
                error.remediation()
            )
        );
    }

    #[test]
    fn an_empty_setting_asks_nothing_of_the_engine() {
        require_collection_lengths_apply(&CollectionDimensions::default(), "turso", false, || {
            panic!("the model's length is not needed without the setting")
        })
        .expect("an empty setting applies anywhere");
    }

    #[test]
    fn a_vector_store_that_cannot_apply_it_refuses_the_setting() {
        let set = lengths(json!({"Entity_name": 8}));
        let error = require_collection_lengths_apply(&set, "turso", false, || 16)
            .expect_err("turso cannot apply it");
        assert_eq!(
            error.to_string(),
            "VECTOR_COLLECTION_DIMENSIONS is set, but the 'turso' vector store does not support \
             shorter vectors per collection; only LanceDB and pgvector do."
        );
    }

    #[test]
    fn a_store_that_applies_it_takes_lengths_up_to_the_models() {
        let set = lengths(json!({"Entity_name": 8, "EntityType_name": 16}));
        require_collection_lengths_apply(&set, "lancedb", true, || 16).expect("fits the model");
    }

    #[test]
    fn a_length_above_the_models_is_refused() {
        let set = lengths(json!({"Entity_name": 17}));
        let error = require_collection_lengths_apply(&set, "lancedb", true, || 16)
            .expect_err("longer than the model");
        assert_eq!(
            error.to_string(),
            "VECTOR_COLLECTION_DIMENSIONS sets 'Entity_name' to 17, longer than the embedding \
             model's 16."
        );
    }

    #[test]
    fn a_cut_vector_is_its_first_numbers_made_unit_length() {
        let cut = shorten_vector(&[3.0, 4.0, 12.0, 1.0], 2).expect("cut");
        assert!(
            (cut[0] - 0.6).abs() < 1e-6 && (cut[1] - 0.8).abs() < 1e-6,
            "{cut:?}"
        );
        let norm: f32 = cut.iter().map(|v| v * v).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_vector_of_the_wanted_length_is_left_as_it_is() {
        let vector = [3.0_f32, 4.0];
        let kept = shorten_vector(&vector, 2).expect("kept");
        assert!(matches!(kept, Cow::Borrowed(v) if std::ptr::eq(v, &vector[..])));
    }

    #[test]
    fn a_vector_is_never_made_longer_or_from_zeros() {
        let longer = shorten_vector(&[1.0, 2.0], 3).expect_err("cannot grow");
        assert_eq!(
            longer.to_string(),
            "A vector of 2 numbers cannot be cut to 3."
        );
        let zeros = shorten_vector(&[0.0, 0.0, 1.0], 2).expect_err("zero head");
        assert_eq!(
            zeros.to_string(),
            "The first 2 numbers of a vector cannot be made unit length."
        );
        assert!(matches!(
            shorten_vector(&[f32::NAN, 1.0, 1.0], 2),
            Err(ShortenError::NotNormalizable { length: 2 })
        ));
        assert!(matches!(
            shorten_vector(&[f32::INFINITY, 1.0, 1.0], 2),
            Err(ShortenError::NotNormalizable { length: 2 })
        ));
    }

    #[test]
    fn a_query_is_cut_for_a_collection_that_agrees_with_the_setting() {
        let set = lengths(json!({"Entity_name": 2}));
        let cut = set
            .query_for("Entity_name", &[3.0, 4.0, 12.0], 2)
            .expect("agrees");
        assert!(
            (cut[0] - 0.6).abs() < 1e-6 && (cut[1] - 0.8).abs() < 1e-6,
            "{cut:?}"
        );
        // A collection the setting does not name keeps the model's length.
        let query = [3.0_f32, 4.0, 12.0];
        assert!(matches!(
            set.query_for("DocumentChunk_text", &query, 3),
            Ok(Cow::Borrowed(_))
        ));
    }

    #[test]
    fn a_collection_of_another_length_than_set_is_refused() {
        for (value, stored, expected) in [
            (json!({"Entity_name": 2}), 3, 2),
            (json!({}), 2, 3),
            (json!({"Entity_name": 1}), 2, 1),
        ] {
            let error = lengths(value)
                .query_for("Entity_name", &[3.0, 4.0, 12.0], stored)
                .expect_err("another length");
            let mismatch = error
                .collection_length_mismatch()
                .expect("a collection length mismatch");
            assert_eq!(mismatch.collection, "Entity_name");
            assert_eq!(mismatch.stored, stored);
            assert_eq!(mismatch.configured, expected);
            assert!(
                mismatch
                    .remediation()
                    .contains("VECTOR_COLLECTION_DIMENSIONS")
            );
        }
    }

    #[test]
    fn require_length_returns_the_length_set_now() {
        let set = lengths(json!({"Entity_name": 2}));
        assert_eq!(set.require_length("Entity_name", 2, 3).expect("agrees"), 2);
        assert_eq!(
            set.require_length("TextSummary_text", 3, 3)
                .expect("agrees"),
            3
        );
    }

    fn mismatch() -> CollectionVectorLengthMismatch {
        CollectionVectorLengthMismatch {
            collection: "Entity_name".to_string(),
            stored: 3,
            configured: 2,
        }
    }

    #[test]
    fn message_is_pythons() {
        assert_eq!(
            mismatch().to_string(),
            "Collection 'Entity_name' holds vectors of 3 numbers, but it is set to take 2 \
             (its VECTOR_COLLECTION_DIMENSIONS entry, or the embedding model's length when it \
             has none). A collection keeps the length it was created with."
        );
        assert_eq!(
            CollectionVectorLengthMismatch::NAME,
            "CollectionVectorLengthMismatchError"
        );
    }

    #[test]
    fn remediation_names_the_stored_length() {
        assert_eq!(
            mismatch().remediation(),
            "Set 'Entity_name' back to 3 in VECTOR_COLLECTION_DIMENSIONS (or remove the entry, \
             if that is the model's length; LanceDB and pgvector only), or set the embedding \
             model back to the one that built the collection, or delete and rebuild the dataset \
             at the lengths now set."
        );
    }

    #[test]
    fn python_str_is_cognee_api_errors_str() {
        let mismatch = mismatch();
        assert_eq!(
            mismatch.python_str(),
            format!(
                "CollectionVectorLengthMismatchError: {mismatch} (Status code: 409) Fix: {}",
                mismatch.remediation()
            )
        );
    }

    #[test]
    fn dimension_mismatch_reads_as_the_mismatch() {
        let error = VectorDBError::DimensionMismatch {
            collection: "Entity_name".to_string(),
            expected: 3,
            actual: 2,
        };
        assert_eq!(error.collection_length_mismatch(), Some(mismatch()));
        assert_eq!(
            VectorDBError::CollectionNotFound("Entity_name".to_string())
                .collection_length_mismatch(),
            None
        );
    }
}
