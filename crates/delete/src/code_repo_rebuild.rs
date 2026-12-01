//! Marking a dataset's code repositories for re-extraction after one of them
//! was deleted, and the stamps a delete resets. Python's
//! `cluster.mark_dataset_code_repos_for_rebuild` and `_mark_rows_for_rebuild`
//! (`cognee/tasks/code_graph/cluster.py`).
//!
//! A dataset's code repositories are extracted together (one enola cluster),
//! so the ones that remain after a delete still describe the deleted one. A
//! delete never runs enola: it drops the survivors' completion stamps so the
//! next `cognify()` of the dataset rebuilds them. The data-item delete
//! ([`DeleteService::execute`](crate::DeleteService::execute)) does this when
//! the deleted row was a code repository and its dataset survives, as
//! Python's `datasets.delete_data` does.
//!
//! On one shared graph store a data-item or dataset delete also marks the
//! other datasets whose code-repository rows name the deleted repository's
//! `repo_path` ([`datasets_naming_repo_paths`]); Python does not (see that
//! function). A memory-only forget does not.
//!
//! This lives here rather than in `cognee-cognify`, which depends on this
//! crate; `cognee_cognify::code_cluster` re-exposes it for its own callers.

use std::collections::BTreeSet;

use cognee_database::{DatabaseError, DeleteDb};
use cognee_models::Data;
use cognee_models::code_repo::{SOURCE_CODE_REPO, system_metadata_source};
use tracing::{info, warn};
use uuid::Uuid;

/// The `pipeline_status` entries a built code repository is stamped with, and
/// a repository marked for rebuild loses (Python `pipeline_names=
/// ("cognify_pipeline", "code_graph_pipeline")`).
pub const CODE_REPO_REBUILD_PIPELINE_NAMES: &[&str] = &["cognify_pipeline", "code_graph_pipeline"];

/// The `pipeline_status` entries a memory-only forget of one data item
/// resets (Python `_forget_data_memory`: `INDEXING_PIPELINE_NAME` and
/// `COGNIFY_PIPELINE_NAME`). The add stamp, and any other pipeline's
/// (`code_graph_pipeline` included), is kept. This SDK never writes an
/// `indexing_pipeline` stamp, but a store Python also wrote may hold one.
pub const DATA_MEMORY_RESET_PIPELINE_NAMES: &[&str] = &["indexing_pipeline", "cognify_pipeline"];

/// Whether `data` is a code-repository row (`system_metadata.source ==
/// "code_repo"`). Python's `is_code_repo_sourced`.
pub fn is_code_repo_row(data: &Data) -> bool {
    is_code_repo_metadata(data.system_metadata.as_deref())
}

fn is_code_repo_metadata(system_metadata: Option<&str>) -> bool {
    system_metadata_source(system_metadata).as_deref() == Some(SOURCE_CODE_REPO)
}

/// Every code-repository row of a dataset. Python's `dataset_code_repo_rows`.
///
/// # Errors
///
/// The rows cannot be read.
pub async fn dataset_code_repo_rows(
    db: &dyn DeleteDb,
    dataset_id: Uuid,
) -> Result<Vec<Data>, DatabaseError> {
    Ok(db
        .get_dataset_data(dataset_id)
        .await?
        .into_iter()
        .filter(is_code_repo_row)
        .collect())
}

/// Drop these rows' `cognify_pipeline` and `code_graph_pipeline` stamps for
/// the dataset, so the next `cognify()` rebuilds them. Python's
/// `_mark_rows_for_rebuild`. A row that cannot be marked is logged: it costs
/// only a stale cross-repository edge until the dataset is cognified.
///
/// Returns how many rows changed (a row with neither stamp does not).
pub async fn mark_code_repos_for_rebuild(
    db: &dyn DeleteDb,
    dataset_id: Uuid,
    rows: &[Data],
) -> usize {
    let mut changed = 0usize;
    for row in rows {
        match db
            .reset_data_pipeline_status(row.id, dataset_id, CODE_REPO_REBUILD_PIPELINE_NAMES)
            .await
        {
            Ok(true) => changed += 1,
            Ok(false) => {}
            Err(error) => warn!(
                data_id = %row.id,
                dataset_id = %dataset_id,
                "Could not mark the code repository for re-extraction: {error}"
            ),
        }
    }
    changed
}

/// Mark the remaining repositories of a dataset for re-extraction after one
/// was deleted. Python's `mark_dataset_code_repos_for_rebuild`.
///
/// The deleted repository's nodes are gone, and its edges with them. What is
/// left are the other members' facts about it, which only a fresh snapshot
/// without it corrects. That snapshot is not taken here (a delete must not
/// turn into an enola run over the whole dataset) but on the next
/// `cognify()`: the survivors' completion stamps are dropped so cognify
/// processes them again. Only code-repository rows are touched, and only
/// their [`CODE_REPO_REBUILD_PIPELINE_NAMES`] stamps. Never fails: the delete
/// has succeeded.
///
/// Returns how many rows changed.
pub async fn mark_dataset_code_repos_for_rebuild(db: &dyn DeleteDb, dataset_id: Uuid) -> usize {
    let rows = match dataset_code_repo_rows(db, dataset_id).await {
        Ok(rows) => rows,
        Err(error) => {
            warn!(
                "Could not mark the code repositories of dataset {dataset_id} for re-extraction \
                 after a repository was deleted ({error}); cognify() the dataset to rebuild \
                 their graph."
            );
            return 0;
        }
    };
    let changed = mark_code_repos_for_rebuild(db, dataset_id, &rows).await;
    if !rows.is_empty() {
        info!(
            changed,
            candidates = rows.len(),
            "Marked {changed} code repositor{} of dataset {dataset_id} for re-extraction on the \
             next cognify().",
            if changed == 1 { "y" } else { "ies" }
        );
    }
    changed
}

/// The datasets whose code-repository rows name one of `repo_paths`, read
/// after the delete. Rust-only, beyond Python.
///
/// A code node belongs to the first owner that wrote it, so a later load of
/// the same repository in another dataset (skipped or unchanged) owns no
/// node. On one shared graph store, deleting the repository from the first
/// dataset therefore removes nodes the other dataset relies on, and its
/// stamps still say it is built. Python has the same gap
/// (`remember._store_repo`, `datasets.delete_data`). Marking those datasets
/// for rebuild lets their next `cognify()` write the graph again.
///
/// Matching is on the stamped `repo_path` text, so a repository with the
/// same name at another path (which shares node ids) is not found. A
/// dataset whose own load wrote the nodes is marked too, and is rebuilt
/// needlessly. A failed read is logged and yields nothing for that path.
pub async fn datasets_naming_repo_paths<'a>(
    db: &dyn DeleteDb,
    repo_paths: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<Uuid> {
    let mut datasets = BTreeSet::new();
    let unique: BTreeSet<&str> = repo_paths.into_iter().collect();
    for repo_path in unique {
        match db.list_code_repo_path_references(repo_path).await {
            Ok(references) => datasets.extend(references.into_iter().flatten()),
            Err(error) => warn!(
                %repo_path,
                "Could not find the other datasets of a deleted code repository to mark them \
                 for re-extraction: {error}"
            ),
        }
    }
    datasets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_repo_rows_are_recognised_by_their_source_alone() {
        assert!(is_code_repo_metadata(Some(
            r#"{"source":"code_repo","repo_path":"/r"}"#
        )));
        // Python's `is_code_repo_sourced` reads only the source.
        assert!(is_code_repo_metadata(Some(r#"{"source":"code_repo"}"#)));
        assert!(!is_code_repo_metadata(Some(r#"{"source":"code"}"#)));
        assert!(!is_code_repo_metadata(Some("not json")));
        assert!(!is_code_repo_metadata(None));
    }
}
