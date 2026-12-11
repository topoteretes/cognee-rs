#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! SDK-2010, through the shared ops every binding calls.
//!
//! - M33: `forget` honours `opts.tenant`, as add/cognify/update do. Without
//!   it a by-name target resolved to, and deleted, the owner's tenant-less
//!   dataset of that name instead of the requested tenant's.
//! - M34: `update` with an explicit `datasetId` that is not the caller's own
//!   dataset in the caller's tenant is refused before anything is touched.
//!
//! No LLM is needed: data is added without cognify and embeddings use the mock
//! provider.
#![cfg(all(feature = "ladybug", feature = "lancedb"))]

use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

use cognee::add::generate_dataset_id;
use cognee::config::Settings;
use cognee::database::{DeleteDb, IngestDb};
use cognee_bindings_common::ops::{data, pipeline};
use cognee_bindings_common::{HandleState, SdkError};

/// Hermetic settings: every store under a temp dir, a dummy LLM key and the
/// mock embedding provider.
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
        enable_access_control: false,
        ..Settings::default()
    }
}

/// Add one text item to `dataset` with `opts`; returns its data id.
async fn add(state: &HandleState, text: &str, dataset: &str, opts: &Value) -> String {
    let added = pipeline::add(
        state,
        json!({ "type": "text", "text": text }),
        dataset,
        opts,
    )
    .await
    .expect("add");
    let rows = added["added"].as_array().expect("added rows");
    assert_eq!(rows.len(), 1, "{added}");
    rows[0]["id"].as_str().expect("data id").to_owned()
}

/// Whether `dataset_id` still holds any data. Read straight from the
/// database: `datasets::list_data` scopes to the handle's tenant, so it cannot
/// see a tenanted dataset.
async fn holds_data(state: &HandleState, dataset_id: Uuid) -> bool {
    let svc = state.services().await.expect("services");
    !DeleteDb::get_dataset_data(svc.database.as_ref(), dataset_id)
        .await
        .expect("dataset data")
        .is_empty()
}

async fn dataset_exists(state: &HandleState, dataset_id: Uuid) -> bool {
    let svc = state.services().await.expect("services");
    IngestDb::get_dataset(svc.database.as_ref(), dataset_id)
        .await
        .expect("dataset lookup")
        .is_some()
}

/// A handle with a tenant-less `"x"` and a `"x"` in tenant `t`, each holding
/// one document. Returns `(state, tenant, tenant-less id, tenanted id)`.
async fn two_same_named_datasets(dir: &TempDir) -> (HandleState, Uuid, Uuid, Uuid) {
    let state = HandleState::from_settings(settings_under(dir));
    let tenant = Uuid::new_v4();
    add(&state, "tenant-less content", "x", &Value::Null).await;
    add(
        &state,
        "tenanted content",
        "x",
        &json!({ "tenant": tenant.to_string() }),
    )
    .await;
    let owner = state.owner_id().await.expect("owner");
    let plain = generate_dataset_id("x", owner, None);
    let tenanted = generate_dataset_id("x", owner, Some(tenant));
    assert!(holds_data(&state, plain).await && holds_data(&state, tenanted).await);
    (state, tenant, plain, tenanted)
}

/// M33: a by-name `forget` with `opts.tenant` deletes the tenant's `"x"` and
/// leaves the owner's tenant-less `"x"` alone.
#[tokio::test(flavor = "multi_thread")]
async fn forget_by_name_acts_in_the_requested_tenant() {
    let dir = TempDir::new().expect("tempdir");
    let (state, tenant, plain, tenanted) = two_same_named_datasets(&dir).await;

    data::forget(
        &state,
        json!({ "kind": "dataset", "dataset": { "name": "x" } }),
        &json!({ "tenant": tenant.to_string() }),
    )
    .await
    .expect("forget");

    assert!(
        holds_data(&state, plain).await,
        "the tenant-less \"x\" must survive a forget in another tenant"
    );
    assert!(
        !holds_data(&state, tenanted).await && !dataset_exists(&state, tenanted).await,
        "the requested tenant's \"x\" is forgotten"
    );
}

/// M33: a by-id target on the tenanted dataset resolves when the call names
/// its tenant (it was "not found" when the tenant was dropped).
#[tokio::test(flavor = "multi_thread")]
async fn forget_by_id_resolves_a_tenanted_dataset() {
    let dir = TempDir::new().expect("tempdir");
    let (state, tenant, plain, tenanted) = two_same_named_datasets(&dir).await;

    data::forget(
        &state,
        json!({ "kind": "dataset", "dataset": { "id": tenanted.to_string() } }),
        &json!({ "tenant": tenant.to_string() }),
    )
    .await
    .expect("forget by id in the dataset's tenant");

    assert!(!dataset_exists(&state, tenanted).await);
    assert!(holds_data(&state, plain).await);
}

/// M33: `forget all` with `opts.tenant` deletes that tenant's datasets only.
#[tokio::test(flavor = "multi_thread")]
async fn forget_all_acts_in_the_requested_tenant() {
    let dir = TempDir::new().expect("tempdir");
    let (state, tenant, plain, tenanted) = two_same_named_datasets(&dir).await;

    data::forget(
        &state,
        json!({ "kind": "all" }),
        &json!({ "tenant": tenant.to_string() }),
    )
    .await
    .expect("forget all");

    assert!(
        holds_data(&state, plain).await,
        "the tenant-less datasets survive a forget-all in another tenant"
    );
    assert!(!holds_data(&state, tenanted).await);
}

/// M33: a malformed tenant is refused (as by every other op), not ignored.
#[tokio::test(flavor = "multi_thread")]
async fn forget_refuses_a_malformed_tenant() {
    let dir = TempDir::new().expect("tempdir");
    let (state, _tenant, plain, tenanted) = two_same_named_datasets(&dir).await;

    let err = data::forget(
        &state,
        json!({ "kind": "dataset", "dataset": { "name": "x" } }),
        &json!({ "tenant": 123 }),
    )
    .await
    .expect_err("a non-string tenant is invalid");
    assert!(matches!(err, SdkError::Validation(_)), "got {err:?}");
    assert!(holds_data(&state, plain).await && holds_data(&state, tenanted).await);
}

/// M34: `update` with a `datasetId` that is not the caller's own dataset in
/// the caller's tenant is refused, and the document is untouched. The
/// tenanted dataset is owned by this handle's owner but in tenant `t`; acting
/// tenant-less it is not the caller's dataset (Python's
/// `get_authorized_dataset` is tenant-filtered). An unknown id answers alike.
#[tokio::test(flavor = "multi_thread")]
async fn update_refuses_a_dataset_outside_the_callers_tenant() {
    let dir = TempDir::new().expect("tempdir");
    let state = HandleState::from_settings(settings_under(&dir));
    let tenant = Uuid::new_v4();
    let data_id = add(
        &state,
        "the tenant's document",
        "x",
        &json!({ "tenant": tenant.to_string() }),
    )
    .await;
    let owner = state.owner_id().await.expect("owner");
    let tenanted = generate_dataset_id("x", owner, Some(tenant));
    let svc = state.services().await.expect("services");
    let hash_before = IngestDb::get_data(svc.database.as_ref(), data_id.parse().unwrap())
        .await
        .unwrap()
        .expect("row")
        .content_hash;

    for dataset_id in [tenanted, Uuid::new_v4()] {
        let err = data::update(
            &state,
            &data_id,
            json!({ "type": "text", "text": "hijacked" }),
            "x",
            &json!({ "datasetId": dataset_id.to_string() }),
        )
        .await
        .expect_err("a dataset outside the caller's tenant is refused");
        assert!(
            err.to_string().to_lowercase().contains("permission denied"),
            "{dataset_id}: got {err}"
        );
        let row = IngestDb::get_data(svc.database.as_ref(), data_id.parse().unwrap())
            .await
            .unwrap()
            .expect("the row is kept");
        assert_eq!(row.content_hash, hash_before, "the content is unchanged");
        assert!(holds_data(&state, tenanted).await);
    }
}
