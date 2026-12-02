#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! The `improve` op reports each stage's `run` (SDK-1694 F7): a completed
//! memify stage on an existing dataset carries its `memify_pipeline` run in
//! camelCase, every other stage `null`. No LLM is reached: the dataset holds
//! one added (not cognified) item, the session-fed stages skip without
//! sessions and `global_context_index` builds from entities.

use serde_json::json;
use tempfile::TempDir;

use cognee::config::Settings;
use cognee_bindings_common::HandleState;
use cognee_database::PipelineRunStatus;

fn settings_under(dir: &TempDir) -> Settings {
    let root = dir.path();
    Settings {
        sections: [
            (
                "relational.url".to_string(),
                json!(format!(
                    "sqlite://{}?mode=rwc",
                    root.join("cognee.db").display()
                )),
            ),
            ("embedding.provider".to_string(), json!("mock")),
            ("llm.api_key".to_string(), json!("sk-test")),
        ]
        .into(),
        data_root_directory: root.join("data").to_string_lossy().into_owned(),
        system_root_directory: root.join("sys").to_string_lossy().into_owned(),
        ..Settings::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_completed_memify_stage_reports_its_run_and_the_others_null() {
    let dir = TempDir::new().expect("tempdir");
    let state = HandleState::from_settings(settings_under(&dir));

    // A dataset that does not exist yet: `global_context_index` completes
    // with nothing to index and no run, as Python has no run without one.
    let missing = cognee_bindings_common::ops::memory::run_improve(
        &state,
        &json!({ "datasetName": "run_ds", "reviewConflicts": false }),
    )
    .await
    .expect("improve on a missing dataset");
    for stage in missing["stages"].as_array().expect("stages") {
        assert_eq!(stage["run"], serde_json::Value::Null, "{stage}");
    }

    cognee_bindings_common::ops::pipeline::add(
        &state,
        json!({ "type": "text", "text": "Ada Lovelace wrote the first program." }),
        "run_ds",
        &serde_json::Value::Null,
    )
    .await
    .expect("add");

    let result = cognee_bindings_common::ops::memory::run_improve(
        &state,
        &json!({ "datasetName": "run_ds", "reviewConflicts": false }),
    )
    .await
    .expect("improve");
    let dataset_id = result["datasetId"]
        .as_str()
        .expect("dataset id")
        .to_string();
    let stages = result["stages"].as_array().expect("stages");
    assert_eq!(stages.len(), 9, "{result}");
    for stage in stages {
        let name = stage["stage"].as_str().unwrap_or_default();
        if name != "global_context_index" {
            assert_eq!(stage["run"], serde_json::Value::Null, "{stage}");
        }
    }
    let index = stages
        .iter()
        .find(|stage| stage["stage"] == "global_context_index")
        .expect("global_context_index stage");
    assert_eq!(index["status"], "completed", "{index}");
    let run = &index["run"];
    assert_eq!(run["status"], "PipelineRunCompleted", "{run}");
    assert_eq!(run["datasetId"], dataset_id, "{run}");
    assert_eq!(run["datasetName"], "run_ds", "{run}");
    assert_eq!(run["payload"], serde_json::Value::Null, "{run}");
    assert_eq!(run["dataIds"], json!([]), "{run}");
    let run_id = run["pipelineRunId"].as_str().expect("pipelineRunId");
    assert_eq!(
        run["dataIngestionInfo"],
        json!([{
            "runInfo": {
                "status": "PipelineRunCompleted",
                "pipelineRunId": run_id,
                "datasetId": dataset_id,
                "datasetName": "run_ds",
                "payload": null,
                "dataIngestionInfo": null,
            },
            "dataId": null,
        }]),
        "{run}"
    );

    // Since SDK-1694 F6 the run id names the stage's `memify_pipeline` rows.
    let svc = state.services().await.expect("services");
    let rows = svc
        .database
        .clone()
        .pipeline_runs()
        .list_recent(Some(dataset_id.parse().expect("uuid")), 50)
        .await
        .expect("pipeline runs");
    assert!(
        rows.iter()
            .any(|row| row.pipeline_run_id.to_string() == run_id
                && row.pipeline_name == "memify_pipeline"
                && row.status == PipelineRunStatus::Completed),
        "no COMPLETED memify_pipeline row for {run_id}: {rows:?}"
    );

    // A rerun with no writes in between has nothing to index: the stage is
    // `already_completed` and reports no run.
    let rerun = cognee_bindings_common::ops::memory::run_improve(
        &state,
        &json!({ "datasetName": "run_ds", "reviewConflicts": false }),
    )
    .await
    .expect("rerun");
    let index = rerun["stages"]
        .as_array()
        .expect("stages")
        .iter()
        .find(|stage| stage["stage"] == "global_context_index")
        .expect("global_context_index stage");
    assert_eq!(index["status"], "already_completed", "{index}");
    assert_eq!(index["run"], serde_json::Value::Null, "{index}");
}
