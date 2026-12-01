//! The `memify_pipeline` run each memify-backed improve stage records in
//! `pipeline_runs` (SDK-1694 F6).
//!
//! Python runs `feedback_weights`, `persist_session_qa`, `persist_agent_traces`
//! (each pass) and `global_context_index` through `run_memify_tasks`
//! (`cognee/modules/memify/run_memify_tasks.py:70-81@e27c7903`), one
//! `run_pipeline` run named `memify_pipeline` over the stage's dataset.
//! `run_tasks` writes its rows (`cognee/modules/pipelines/operations/run_tasks.py:126-131,
//! 379-389, 404-430`):
//!
//! * a `DATASET_PROCESSING_STARTED` row before any work, `run_info`
//!   `{"recovery_lock": <token>}` (`log_pipeline_run_start.py:25-40`), with no
//!   parent;
//! * then `DATASET_PROCESSING_COMPLETED` (`run_info` `{}`,
//!   `log_pipeline_run_complete.py:26-46`) or `DATASET_PROCESSING_ERRORED`
//!   (`{"error": …}`, `log_pipeline_run_error.py`), whose
//!   `parent_operation_id` is the enclosing `improve` operation's id.
//!
//! All rows share one fresh `pipeline_run_id` (`generate_pipeline_run_id`
//! is `uuid4()`), the `pipeline_id` is `uuid5(OID, "{user}memify_pipeline{dataset}")`
//! (`generate_pipeline_id`) and `user_id` is the triggering user. The
//! completed run is what the stage reports in its `run`
//! (`StageResult.from_pipeline_run`), so its `pipeline_run_id` names these
//! rows.
//!
//! The parent link is what keeps a stage's own run out of the next
//! `global_context_index` change check (see [`super::watermark`]): Python
//! leaves out the stamped operation's runs, and only those.
//!
//! Rust runs the stages' work without a pipeline executor, so this writes the
//! rows around it. A stage that may create its dataset mid-run
//! (`persist_session_qa`, `persist_agent_traces`, `feedback_weights` before
//! them) starts the run once the dataset exists: Python resolves (and
//! creates) the dataset before any stage runs, so its run always has one. A
//! run whose dataset never comes to exist writes no row and reports no `run`.
//! Writes are best-effort: a failed write is logged and the stage's own
//! outcome stands, but a stage reports its `run` only when the run's terminal
//! row was written, so a reported `pipeline_run_id` always names the run's
//! latest row. Without a relational database (no repository) nothing is
//! written and no stage reports a `run`.
//!
//! The `STARTED` row names an ownership marker only when the run has a marker
//! directory (`CognifyConfig::run_ownership_dir` of the improve run); a host
//! that leaves it `None` gets rows startup recovery can never close.

use std::path::PathBuf;
use std::sync::Arc;

use cognee_core::RunOwnership;
use cognee_core::pipeline_run_registry::{
    run_info_for_completed, run_info_for_errored, run_info_for_started,
};
use cognee_database::{PipelineRunEntry, PipelineRunRepository, PipelineRunStatus};
use tracing::warn;
use uuid::Uuid;

use super::result::StageRunInfo;

/// The `pipeline_runs` name of a memify-backed stage's run (Python
/// `run_memify_tasks`' `pipeline_name`).
pub const MEMIFY_PIPELINE_NAME: &str = "memify_pipeline";

/// One stage's `memify_pipeline` run.
pub(crate) struct MemifyRun {
    run_id: Uuid,
    /// The improve operation's id: the terminal row's `parent_operation_id`.
    operation_id: Uuid,
    user_id: Uuid,
    repo: Option<Arc<dyn PipelineRunRepository>>,
    ownership_dir: Option<PathBuf>,
    /// Set once the `STARTED` row is written: its dataset and the run's
    /// ownership marker, held until the terminal row.
    started: Option<Started>,
}

struct Started {
    dataset_id: Uuid,
    ownership: Option<RunOwnership>,
}

impl MemifyRun {
    pub(crate) fn new(
        operation_id: Uuid,
        user_id: Uuid,
        repo: Option<Arc<dyn PipelineRunRepository>>,
        ownership_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            run_id: Uuid::new_v4(),
            operation_id,
            user_id,
            repo,
            ownership_dir,
            started: None,
        }
    }

    fn pipeline_id(&self, dataset_id: Uuid) -> Uuid {
        cognee_core::pipeline::deterministic_pipeline_id(
            Some(MEMIFY_PIPELINE_NAME),
            Some(self.user_id),
            Some(dataset_id),
        )
        .unwrap_or_else(Uuid::new_v4)
    }

    async fn write(
        &self,
        dataset_id: Uuid,
        status: PipelineRunStatus,
        run_info: serde_json::Value,
    ) -> bool {
        let Some(repo) = self.repo.as_ref() else {
            return false;
        };
        let terminal = status != PipelineRunStatus::Started;
        let entry = PipelineRunEntry {
            pipeline_run_id: self.run_id,
            pipeline_id: self.pipeline_id(dataset_id),
            pipeline_name: MEMIFY_PIPELINE_NAME,
            dataset_id: Some(dataset_id),
            status: status.clone(),
            run_info: Some(run_info),
            user_id: Some(self.user_id),
            parent_operation_id: terminal.then_some(self.operation_id),
        };
        match repo.log_pipeline_run_entry(entry).await {
            Ok(_) => true,
            Err(e) => {
                warn!(
                    pipeline_run_id = %self.run_id,
                    ?status,
                    "improve: could not record the stage's memify run (non-fatal): {e}"
                );
                false
            }
        }
    }

    /// Write the `STARTED` row, once `dataset_id` is known; a no-op when it
    /// is `None` or the row is already written.
    pub(crate) async fn start(&mut self, dataset_id: Option<Uuid>) {
        let Some(dataset_id) = dataset_id else {
            return;
        };
        if self.started.is_some() || self.repo.is_none() {
            return;
        }
        let mut ownership = self.ownership_dir.as_deref().map(RunOwnership::acquire);
        let token = ownership.as_ref().and_then(RunOwnership::token);
        if !self
            .write(
                dataset_id,
                PipelineRunStatus::Started,
                run_info_for_started(token),
            )
            .await
            && let Some(ownership) = ownership.as_mut()
        {
            // No row names the marker, so nothing could ever recover it.
            ownership.mark_closed();
        }
        self.started = Some(Started {
            dataset_id,
            ownership,
        });
    }

    /// Write the terminal row and return the run's dataset, `None` when the
    /// run has no dataset or the terminal row was not written.
    async fn finish(
        mut self,
        dataset_id: Option<Uuid>,
        status: PipelineRunStatus,
        run_info: serde_json::Value,
    ) -> Option<Uuid> {
        let dataset_id = self
            .started
            .as_ref()
            .map(|started| started.dataset_id)
            .or(dataset_id)?;
        self.start(Some(dataset_id)).await;
        if !self.write(dataset_id, status, run_info).await {
            // Python marks the marker closed only once the terminal row is
            // written (`run_tasks.py:390`); otherwise the run still reads
            // `STARTED` and startup recovery needs the marker to close it.
            return None;
        }
        if let Some(ownership) = self
            .started
            .as_mut()
            .and_then(|started| started.ownership.as_mut())
        {
            ownership.mark_closed();
        }
        Some(dataset_id)
    }

    /// Close the run as `COMPLETED` and return the run the stage reports.
    /// `None` when the run has no dataset or its `COMPLETED` row was not
    /// written (no repository, or a failed write): a reported run id always
    /// names the run's latest row.
    pub(crate) async fn complete(
        self,
        dataset_id: Option<Uuid>,
        dataset_name: &str,
    ) -> Option<StageRunInfo> {
        let run_id = self.run_id;
        let dataset_id = self
            .finish(
                dataset_id,
                PipelineRunStatus::Completed,
                run_info_for_completed(),
            )
            .await?;
        Some(StageRunInfo {
            pipeline_run_id: run_id,
            dataset_id,
            dataset_name: dataset_name.to_string(),
        })
    }

    /// Close the run as `ERRORED` with `error` (Python's
    /// `log_pipeline_run_error`). No row when the run has no dataset.
    pub(crate) async fn fail(self, dataset_id: Option<Uuid>, error: &str) {
        self.finish(
            dataset_id,
            PipelineRunStatus::Errored,
            run_info_for_errored(error),
        )
        .await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]
mod tests {
    use cognee_database::{DatabaseConnection, RelationalDb, connect, initialize};

    use super::*;

    async fn repo() -> (Arc<DatabaseConnection>, Arc<dyn PipelineRunRepository>) {
        let db = Arc::new(connect("sqlite::memory:").await.unwrap());
        initialize(&db).await.unwrap();
        let repo = Arc::clone(&db).pipeline_runs();
        (db, repo)
    }

    /// `STARTED` (no parent, the marker's token) then `COMPLETED` (`{}`, the
    /// operation as parent), one run id, the memify `pipeline_id`.
    #[tokio::test]
    async fn a_completed_run_writes_started_then_completed() {
        let (_db, repo) = repo().await;
        let dir = tempfile::tempdir().unwrap();
        let (operation, user, dataset) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let before = chrono::Utc::now() - chrono::Duration::seconds(1);
        let mut run = MemifyRun::new(
            operation,
            user,
            Some(Arc::clone(&repo)),
            Some(dir.path().into()),
        );
        run.start(Some(dataset)).await;
        let info = run.complete(None, "ds").await.expect("a run");

        assert_eq!(info.dataset_id, dataset);
        assert_eq!(info.dataset_name, "ds");
        let latest = repo
            .get_pipeline_run(info.pipeline_run_id)
            .await
            .unwrap()
            .expect("the run id names rows");
        assert_eq!(latest.status, PipelineRunStatus::Completed);
        assert_eq!(latest.pipeline_name, MEMIFY_PIPELINE_NAME);
        assert_eq!(latest.dataset_id, Some(dataset));
        assert_eq!(latest.user_id, Some(user));
        assert_eq!(latest.run_info, Some(serde_json::json!({})));
        assert_eq!(
            Some(latest.pipeline_id),
            cognee_core::pipeline::deterministic_pipeline_id(
                Some(MEMIFY_PIPELINE_NAME),
                Some(user),
                Some(dataset)
            )
        );
        let rows = repo.list_recent(Some(dataset), 10).await.unwrap();
        let started = rows
            .iter()
            .find(|row| row.status == PipelineRunStatus::Started)
            .expect("a STARTED row");
        let token = cognee_core::pipeline_run_registry::recovery_lock_of(started.run_info.as_ref())
            .expect("STARTED names an ownership marker");
        assert!(
            !dir.path().join(token.to_string()).exists(),
            "the terminal row removes the marker"
        );
        assert_eq!(rows.len(), 2);
        // The terminal row names the operation, so leaving the operation out
        // leaves out both rows of its run (the `STARTED` one by run id).
        let count = |exclude: Vec<Uuid>| {
            let repo = Arc::clone(&repo);
            async move {
                repo.count_runs_created_after(before, Some(dataset), &[], &exclude)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(count(vec![]).await, 2);
        assert_eq!(count(vec![operation]).await, 0);
        assert_eq!(count(vec![Uuid::new_v4()]).await, 2);
    }

    /// A run that never got a dataset writes nothing and reports nothing.
    #[tokio::test]
    async fn a_run_without_a_dataset_writes_no_row() {
        let (_db, repo) = repo().await;
        let mut run = MemifyRun::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            Some(Arc::clone(&repo)),
            None,
        );
        run.start(None).await;
        assert!(run.complete(None, "ds").await.is_none());
        assert!(repo.list_recent(None, 10).await.unwrap().is_empty());
    }

    /// Without a repository nothing is written, so the stage reports no run:
    /// a reported run id must name a row.
    #[tokio::test]
    async fn a_run_without_a_repository_reports_no_run() {
        let mut run = MemifyRun::new(Uuid::new_v4(), Uuid::new_v4(), None, None);
        run.start(Some(Uuid::new_v4())).await;
        assert!(run.complete(None, "ds").await.is_none());
    }

    /// A `COMPLETED` row that could not be written reports no run, and the
    /// marker stays on disk so startup recovery can close the `STARTED` row.
    #[tokio::test]
    async fn a_run_whose_terminal_row_fails_reports_no_run() {
        let (db, repo) = repo().await;
        let dir = tempfile::tempdir().unwrap();
        let dataset = Uuid::new_v4();
        let mut run = MemifyRun::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            Some(Arc::clone(&repo)),
            Some(dir.path().into()),
        );
        run.start(Some(dataset)).await;
        let rows = repo.list_recent(Some(dataset), 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        let token = cognee_core::pipeline_run_registry::recovery_lock_of(rows[0].run_info.as_ref())
            .expect("STARTED names an ownership marker");

        cognee_database::close(&db).await.unwrap();
        assert!(run.complete(None, "ds").await.is_none());
        assert!(
            dir.path().join(token.to_string()).exists(),
            "the marker outlives a run whose terminal row is missing"
        );
    }

    /// A dataset that appeared during the stage gets both rows at the end.
    #[tokio::test]
    async fn a_failed_run_on_a_late_dataset_writes_started_then_errored() {
        let (_db, repo) = repo().await;
        let dataset = Uuid::new_v4();
        let run = MemifyRun::new(
            Uuid::new_v4(),
            Uuid::new_v4(),
            Some(Arc::clone(&repo)),
            None,
        );
        let run_id = run.run_id;
        run.fail(Some(dataset), "boom").await;
        let rows = repo.list_recent(Some(dataset), 10).await.unwrap();
        assert_eq!(rows.len(), 2);
        let latest = repo.get_pipeline_run(run_id).await.unwrap().unwrap();
        assert_eq!(latest.status, PipelineRunStatus::Errored);
        assert_eq!(latest.run_info, Some(serde_json::json!({"error": "boom"})));
    }
}
