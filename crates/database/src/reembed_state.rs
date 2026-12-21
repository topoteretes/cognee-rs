//! The re-embed state a dataset's `dataset_database` row records, and the
//! refusal of a dataset whose re-embed has not finished (Python's
//! `ensure_embedding_model_matches.REEMBED_KEY` and
//! `DatasetReembedIncompleteError`; SDK-2172).
//!
//! It lives here, below the component layer, so that an entry point that
//! writes to a dataset without opening its stores (`add`) can refuse it from
//! the row alone ([`unfinished_reembed`]).
//!
//! While `cognee::api::reembed_dataset` runs, and after one that was
//! interrupted or failed, the row's `vector_database_connection_info` holds
//! [`EMBEDDING_REEMBED_KEY`]: the model and width the dataset is moving to and,
//! once its collections are staged, [`STAGED_COLLECTIONS_KEY`]. Such a dataset
//! holds vectors of two models, so every other bind of it is refused with
//! [`DatasetReembedIncomplete`] until the re-embed finishes.

use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use crate::traits::{DatasetDatabaseDb, DatasetDatabaseRecord};
use crate::types::DatabaseError;

/// The connection-info key of an unfinished re-embed (Python `REEMBED_KEY`).
pub const EMBEDDING_REEMBED_KEY: &str = "embedding_reembed";
/// Under [`EMBEDDING_REEMBED_KEY`]: the collections the re-embed has staged
/// and is replacing (Python `STAGED_COLLECTIONS_KEY`).
pub const STAGED_COLLECTIONS_KEY: &str = "staged_collections";

/// A re-embed of the dataset started and did not finish, so its vectors are
/// in two states (Python's `DatasetReembedIncompleteError`, HTTP 409).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error(
    "Dataset {dataset_id} is being re-embedded with '{target_model}', or a re-embed of it \
     stopped before it finished. It cannot be used until the re-embed completes."
)]
pub struct DatasetReembedIncomplete {
    /// The dataset refused.
    pub dataset_id: Uuid,
    /// The model the re-embed moves it to (`None` in Python when the row
    /// names none, rendered as Python renders it).
    pub target_model: String,
}

/// The text between the dataset id and the target model.
const AFTER_ID: &str = " is being re-embedded with '";
/// The text after the target model.
const AFTER_MODEL: &str = "', or a re-embed of it stopped before it finished.";

impl DatasetReembedIncomplete {
    /// Python's error name.
    pub const NAME: &'static str = "DatasetReembedIncompleteError";

    /// Python's HTTP status for it (`409 Conflict`).
    pub const STATUS_CODE: u16 = 409;

    /// What the caller can do about it: Python's remediation, verbatim.
    pub fn remediation(&self) -> String {
        format!(
            "If a cognee upgrade or a reembed_dataset call is re-embedding it now, wait for that \
             to finish. If none is running, continue where it stopped: run `cognee-cli upgrade` \
             if it began during an upgrade, else run reembed_dataset for it again with '{}'.",
            self.target_model
        )
    }

    /// The error as Python's `str(CogneeApiError)` renders it:
    /// `"<NAME>: <message> (Status code: 409) Fix: <remediation>"`.
    pub fn python_str(&self) -> String {
        format!(
            "{}: {} (Status code: {}) Fix: {}",
            Self::NAME,
            self,
            Self::STATUS_CODE,
            self.remediation()
        )
    }

    /// The refusal `row` records: `Some` when its vector connection info
    /// holds [`EMBEDDING_REEMBED_KEY`], whatever model is configured.
    pub fn recorded_in(row: &DatasetDatabaseRecord) -> Option<Self> {
        let reembed = row
            .vector_database_connection_info
            .get(EMBEDDING_REEMBED_KEY)?;
        Some(Self {
            dataset_id: row.dataset_id,
            target_model: reembed
                .get("embedding_model")
                .and_then(Value::as_str)
                .unwrap_or("None")
                .to_string(),
        })
    }

    /// The refusal a message carries, if it carries one. A per-dataset bind
    /// failure reaches most callers as the message of a graph or vector
    /// error, so the bindings and the HTTP server find it in the text, as
    /// they find `STORE_IN_USE` (`cognee_utils::mentions_store_in_use`).
    pub fn find_in(message: &str) -> Option<Self> {
        let at = message.find(AFTER_ID)?;
        let id_start = at.checked_sub(36)?;
        let dataset_id = Uuid::parse_str(message.get(id_start..at)?).ok()?;
        if !message[..id_start].ends_with("Dataset ") {
            return None;
        }
        let model_start = at + AFTER_ID.len();
        let model_len = message[model_start..].find(AFTER_MODEL)?;
        Some(Self {
            dataset_id,
            target_model: message[model_start..model_start + model_len].to_string(),
        })
    }
}

/// The unfinished re-embed `dataset_id`'s `dataset_database` row records,
/// if it has a row and the row records one. Reads the row only: no store of
/// the dataset is opened.
pub async fn unfinished_reembed(
    db: &dyn DatasetDatabaseDb,
    dataset_id: Uuid,
) -> Result<Option<DatasetReembedIncomplete>, DatabaseError> {
    Ok(db
        .get_dataset_database(dataset_id)
        .await?
        .as_ref()
        .and_then(DatasetReembedIncomplete::recorded_in))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    fn refusal() -> DatasetReembedIncomplete {
        DatasetReembedIncomplete {
            dataset_id: Uuid::from_u128(7),
            target_model: "it's-a-model".to_string(),
        }
    }

    #[test]
    fn the_message_and_remediation_are_pythons() {
        assert_eq!(
            refusal().to_string(),
            "Dataset 00000000-0000-0000-0000-000000000007 is being re-embedded with \
             'it's-a-model', or a re-embed of it stopped before it finished. It cannot be used \
             until the re-embed completes."
        );
        assert!(
            refusal()
                .remediation()
                .ends_with("else run reembed_dataset for it again with 'it's-a-model'.")
        );
        assert!(
            refusal()
                .python_str()
                .starts_with("DatasetReembedIncompleteError: Dataset 0000")
        );
    }

    #[test]
    fn it_is_found_in_a_wrapping_message() {
        let wrapped = format!("Storage error: per-dataset storage: {}", refusal());
        assert_eq!(DatasetReembedIncomplete::find_in(&wrapped), Some(refusal()));
        assert_eq!(
            DatasetReembedIncomplete::find_in("Storage error: nope"),
            None
        );
        assert_eq!(
            DatasetReembedIncomplete::find_in(" is being re-embedded with 'x', or a re-embed"),
            None
        );
    }
}
