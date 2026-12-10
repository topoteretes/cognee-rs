#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
//! Integration tests for `PgGraphAdapter` using the shared GraphDBTrait test suite.
//!
//! These tests require a running PostgreSQL instance. Set `PGGRAPH_TEST_URL` to a
//! Postgres connection string, e.g.:
//!
//!   PGGRAPH_TEST_URL="postgres://user:pass@localhost:5432/cognee_test_graph"
//!
//! Tests are skipped automatically when the variable is absent.
//!
//! Each case provisions its **own throwaway database** on that server and drops
//! it again afterwards, so nothing is shared and nothing is wiped. The URL's own
//! database is only ever used to reach the server — pointing `PGGRAPH_TEST_URL`
//! at a database you actually keep data in is safe. The role it names needs
//! `CREATEDB`; see [`cognee_test_utils::create_temp_postgres_db`] for the full
//! rationale.
#![cfg(feature = "postgres")]
#![allow(
    clippy::disallowed_methods,
    reason = "tests drive configuration through the process env"
)]

mod common;

use cognee_graph::PgGraphAdapter;
use cognee_test_utils::{TempPostgresDb, create_temp_postgres_db};

/// Read the connection URL or return `None` to skip.
fn test_url() -> Option<String> {
    std::env::var("PGGRAPH_TEST_URL").ok()
}

/// Provision a throwaway database for one case.
///
/// `None` means one thing only: no URL was configured, so the caller should
/// skip. Once a URL *is* set, a failure to provision is a real defect and panics
/// with the underlying error; the same goes for the connect/migrate step in the
/// macro below. These used to be `.ok()?`-ed into the same `None`, so an adapter
/// regression (a migrator collision, say) surfaced as "PGGRAPH_TEST_URL not set"
/// and sent whoever read the CI log hunting for a broken service container
/// instead.
///
/// This deliberately stops at the database and does **not** build the adapter:
/// everything that can panic after `CREATE DATABASE` has to run inside the
/// macro's cleanup guard, or that panic strands the database. `CREATE DATABASE`
/// is the last fallible step inside the helper, so an `Err` here means no
/// database exists yet and there is nothing to drop.
///
/// The database is empty by construction, so the old `delete_graph()` "clean
/// slate" wipe is gone: it is no longer needed, and it is what made the shared
/// database unsafe to point at anything real in the first place.
async fn temp_db() -> Option<TempPostgresDb> {
    let base_url = test_url()?;
    Some(
        create_temp_postgres_db(&base_url)
            .await
            .expect("PGGRAPH_TEST_URL is set, so CREATE DATABASE must succeed on that server"),
    )
}

/// Register a shared-suite case as a test with a database of its own.
///
/// No `#[serial]`: the cases share no state any more, which is the point — an
/// in-process serial guard does nothing under `cargo nextest`, where every test
/// gets its own process.
///
/// **Everything fallible runs inside the spawned task**, adapter construction
/// included, so a panic arrives as a `JoinError` instead of unwinding straight
/// out of the test function. `TempPostgresDb::cleanup` is `async` and so cannot
/// live in a `Drop` impl; without catching the panic here a red case would
/// strand its database on the server, and across 32 cases that turns one failing
/// run into a manual cleanup chore. Building the adapter *outside* the guard
/// would have left exactly that hole on the connect/migrate path — the one
/// failure this suite most exists to catch. The panic is re-raised unchanged
/// afterwards, so libtest/nextest still report the original failure and message.
///
/// The one leak this cannot cover is a test hard-killed rather than unwound
/// (nextest's `slow-timeout` terminate-after, or a `SIGKILL`), which no async
/// cleanup can survive; the databases are uniquely named, so the fallback is
/// dropping stragglers by hand.
macro_rules! pggraph_test {
    ($name:ident) => {
        #[tokio::test]
        async fn $name() {
            let Some(tmp) = temp_db().await else {
                eprintln!("PGGRAPH_TEST_URL not set — skipping {}", stringify!($name));
                return;
            };
            let url = tmp.url().to_string();
            let outcome = tokio::spawn(async move {
                let db = PgGraphAdapter::new(&url)
                    .await
                    .expect("PGGRAPH_TEST_URL is set, so the adapter must connect and migrate");
                common::$name(&db).await;
                // Hand the pooled connections back before the database is
                // dropped, so cleanup does not have to lean on `WITH (FORCE)`.
                drop(db);
            })
            .await;
            tmp.cleanup().await;
            if let Err(join_err) = outcome {
                // A `JoinError` here can only be a panic: the task is never
                // aborted and its handle is awaited immediately, so there is no
                // cancellation path. Assert that rather than leaning on it —
                // `into_panic()` panics on a cancelled task, which would replace
                // the real failure with a confusing one.
                assert!(
                    join_err.is_panic(),
                    "the case task was cancelled instead of panicking, which this harness never does: {join_err}"
                );
                std::panic::resume_unwind(join_err.into_panic());
            }
        }
    };
}

pggraph_test!(test_initialize_is_empty);
pggraph_test!(test_add_and_get_node);
pggraph_test!(test_add_nodes_batch);
pggraph_test!(test_has_node);
pggraph_test!(test_get_nodes_batch);
pggraph_test!(test_delete_node);
pggraph_test!(test_delete_nodes_batch);
pggraph_test!(test_node_upsert_same_id);
pggraph_test!(test_add_nodes_repeated_id_in_one_batch);
pggraph_test!(test_add_edges_repeated_key_in_one_batch);
pggraph_test!(test_add_and_has_edge);
pggraph_test!(test_add_edges_batch);
pggraph_test!(test_edge_upsert_same_key);
pggraph_test!(test_has_edges);
pggraph_test!(test_has_edges_batch_equivalence);
pggraph_test!(test_delete_edge_triples);
pggraph_test!(test_get_edges);
pggraph_test!(test_get_neighbors);
pggraph_test!(test_get_connections);
pggraph_test!(test_get_graph_data);
pggraph_test!(test_get_graph_data_surfaces_created_at);
pggraph_test!(test_get_graph_metrics);
pggraph_test!(test_get_filtered_graph_data);
pggraph_test!(test_get_candidate_nodes_by_label);
pggraph_test!(test_get_nodeset_subgraph_or);
pggraph_test!(test_get_nodeset_subgraph_and);
pggraph_test!(test_get_id_filtered_graph_data);
pggraph_test!(test_delete_graph);
pggraph_test!(test_node_delete_cascades_edges);
pggraph_test!(test_properties_json_round_trip);
pggraph_test!(test_get_neighborhood_depth1);
pggraph_test!(test_get_neighborhood_multiple_seeds);
pggraph_test!(test_get_neighborhood_empty_seeds);
pggraph_test!(test_node_truth_state_round_trip);
pggraph_test!(test_node_truth_state_missing_and_invalid);
pggraph_test!(test_node_truth_state_preserves_other_properties);
pggraph_test!(test_update_node_property_preserves_edges_and_siblings);
pggraph_test!(test_replace_nodes_overwrites);
pggraph_test!(test_node_feedback_weight_round_trip);
pggraph_test!(test_node_feedback_weight_preserves_edges_and_siblings);
pggraph_test!(test_edge_feedback_weight_round_trip);
pggraph_test!(test_edge_feedback_weight_finds_unstamped_edges);
pggraph_test!(test_edge_feedback_weights_by_key);
pggraph_test!(test_learned_properties_survive_upsert);
pggraph_test!(test_property_writes_tolerate_nul_in_value);
pggraph_test!(test_edge_feedback_weight_rejects_non_finite);
pggraph_test!(test_nul_bytes_in_text_are_persistable);
pggraph_test!(test_get_neighborhood_scoped_cap_is_deterministic);
pggraph_test!(test_get_timestamps_in_range_matches_default);
pggraph_test!(test_get_temporal_anchors_matches_default);
pggraph_test!(test_get_top_degree_node_ids_matches_default);
pggraph_test!(test_get_bounded_neighborhood_matches_default);
pggraph_test!(test_get_entity_type_names_matches_default);
pggraph_test!(test_entity_with_several_is_a_edges);
pggraph_test!(test_has_edges_matches_labels_exactly);
pggraph_test!(test_find_edge_type_points_in_use_matches_default);
pggraph_test!(test_find_edge_type_points_follows_edge_changes);
pggraph_test!(test_get_degree_one_nodes_matches_default);
pggraph_test!(test_get_incident_edges);

/// The same shared cases through [`PgGraphAdapter::from_connection`] — the
/// constructor the single-shared-Postgres layout actually uses, and the one
/// whose parameterised statements now each run inside a transaction so they can
/// carry `plan_cache_mode = force_custom_plan` (which `new()` gets as a
/// connection option).
///
/// `new()` runs first only to migrate; the adapter under test wraps a pool
/// whose connect options nobody set, which is the asymmetry being closed.
///
/// A subset rather than all 42: what this adds over the `new()` runs is that
/// wrapping a statement in a transaction did not change its answer, so the
/// cases chosen are one of each statement shape — the `unnest` bulk insert, the
/// `= ANY(array)` read and delete, a single-row read, an edge read, the
/// `LATERAL` induced subgraph, and the recursive neighbourhood. The per-statement
/// settings themselves are pinned by
/// `session_tuning_tests::a_caller_owned_connection_runs_its_statements_with_a_custom_plan`.
macro_rules! pggraph_from_connection_test {
    ($name:ident) => {
        #[tokio::test]
        async fn $name() {
            let Some(tmp) = temp_db().await else {
                eprintln!("PGGRAPH_TEST_URL not set — skipping {}", stringify!($name));
                return;
            };
            let url = tmp.url().to_string();
            let outcome = tokio::spawn(async move {
                // Migrate through the owning constructor, then hand the tables
                // to an adapter over a pool it did not open.
                let migrator = PgGraphAdapter::new(&url)
                    .await
                    .expect("PGGRAPH_TEST_URL is set, so the adapter must connect and migrate");
                migrator.close().await.expect("close the migrating pool");
                let caller_owned = sea_orm::Database::connect(&url)
                    .await
                    .expect("the caller's own pool must connect");
                let db = PgGraphAdapter::from_connection(caller_owned.clone())
                    .await
                    .expect("from_connection must accept a migrated database");
                common::$name(&db).await;
                drop(db);
                // The caller owns this pool, so the caller closes it — the
                // adapter's own `close` is a no-op here by design.
                caller_owned.close().await.expect("close the caller's pool");
            })
            .await;
            tmp.cleanup().await;
            if let Err(join_err) = outcome {
                assert!(
                    join_err.is_panic(),
                    "the case task was cancelled instead of panicking, which this harness never does: {join_err}"
                );
                std::panic::resume_unwind(join_err.into_panic());
            }
        }
    };
}

mod from_connection {
    use super::{common, temp_db};
    use cognee_graph::PgGraphAdapter;

    pggraph_from_connection_test!(test_add_nodes_batch);
    pggraph_from_connection_test!(test_add_nodes_repeated_id_in_one_batch);
    pggraph_from_connection_test!(test_add_edges_repeated_key_in_one_batch);
    pggraph_from_connection_test!(test_get_nodes_batch);
    pggraph_from_connection_test!(test_delete_nodes_batch);
    pggraph_from_connection_test!(test_add_edges_batch);
    pggraph_from_connection_test!(test_get_edges);
    pggraph_from_connection_test!(test_get_connections);
    pggraph_from_connection_test!(test_get_nodeset_subgraph_or);
    pggraph_from_connection_test!(test_get_neighborhood_multiple_seeds);
    pggraph_from_connection_test!(test_get_filtered_graph_data);
    pggraph_from_connection_test!(test_get_candidate_nodes_by_label);
    pggraph_from_connection_test!(test_get_timestamps_in_range_matches_default);
    pggraph_from_connection_test!(test_get_temporal_anchors_matches_default);
    pggraph_from_connection_test!(test_get_bounded_neighborhood_matches_default);
}

/// Postgres only: an `Entity` keeps its first non-empty `description` across
/// runs (SDK-1694 F1, Python SDK-651 `c3f6e0e77`).
///
/// Not a shared contract case: Python's Ladybug and Neo4j adapters still
/// overwrite on every write (their `add_nodes` ignores `replace`), and so do
/// Rust's Ladybug and mock, so the rule is the Postgres adapter's own. The
/// force path that every backend honours is the shared
/// `test_replace_nodes_overwrites`.
mod first_description {
    use super::temp_db;
    use cognee_graph::{GraphDBTrait, PgGraphAdapter};
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
    use serde_json::{Value, json};

    /// Run `body` against a fresh adapter on a throwaway database, with the
    /// suite's cleanup guard.
    async fn with_adapter<F, Fut>(name: &str, body: F)
    where
        F: FnOnce(PgGraphAdapter) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let Some(tmp) = temp_db().await else {
            eprintln!("PGGRAPH_TEST_URL not set — skipping {name}");
            return;
        };
        let url = tmp.url().to_string();
        let outcome = tokio::spawn(async move {
            let db = PgGraphAdapter::new(&url)
                .await
                .expect("PGGRAPH_TEST_URL is set, so the adapter must connect and migrate");
            body(db).await;
        })
        .await;
        tmp.cleanup().await;
        if let Err(join_err) = outcome {
            assert!(
                join_err.is_panic(),
                "the case task was cancelled: {join_err}"
            );
            std::panic::resume_unwind(join_err.into_panic());
        }
    }

    /// One run's copy of the entity `id`, as cognify writes it: a later run of
    /// another document changes its description, its write timestamps, its
    /// source stamps and the per-document properties Python's node does not
    /// carry (`is_a`, `metadata.chunk_id`, `metadata.original_node_id`), and
    /// nothing else. Its `belongs_to_set` holds a NodeSet name, which is
    /// content (see `per_dataset_and_ontology_spellings_are_not_content`).
    fn entity(id: &str, description: Value, run: i64) -> Value {
        json!({
            "id": id, "name": format!("name of {id}"), "type": "Entity", "description": description,
            "created_at": 1_700_000_000_000_i64 + run, "updated_at": 1_700_000_000_000_i64 + run,
            "source_pipeline": format!("pipeline-{run}"), "source_task": format!("task-{run}"),
            "source_node_set": format!("set-{run}"), "source_user": format!("user-{run}"),
            "source_content_hash": format!("hash-{run}"),
            "relations": [format!("relation-{run}")],
            "is_a": format!("type-{run}"),
            "metadata": {
                "index_fields": ["name"],
                "chunk_id": format!("chunk-{run}"),
                "original_node_id": format!("node-{run}"),
            },
            "importance_weight": 0.5, "belongs_to_set": ["dataset"],
        })
    }

    async fn stored(db: &PgGraphAdapter, id: &str) -> serde_json::Map<String, Value> {
        db.get_node(id)
            .await
            .unwrap()
            .expect("node exists")
            .into_iter()
            .map(|(k, v)| (k.into_owned(), v))
            .collect()
    }

    /// The `updated_at` column, which a kept row does not move.
    async fn updated_column(db: &PgGraphAdapter, id: &str) -> String {
        db.connection()
            .query_one(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "SELECT updated_at::text AS u FROM graph_node WHERE id = $1",
                [id.into()],
            ))
            .await
            .unwrap()
            .expect("row")
            .try_get("", "u")
            .unwrap()
    }

    #[tokio::test]
    async fn a_second_run_keeps_the_first_non_empty_description() {
        with_adapter(
            "a_second_run_keeps_the_first_non_empty_description",
            |db| async move {
                let first = entity("e", json!("Alice, an engineer."), 1);
                db.add_nodes_raw(vec![first.clone()]).await.unwrap();
                let before = updated_column(&db, "e").await;

                db.add_nodes_raw(vec![entity("e", json!("Alice, who lives in Paris."), 2)])
                    .await
                    .unwrap();

                // The whole stored row is kept: the description, the timestamps,
                // every source stamp and `relations`, as in Python.
                let node = stored(&db, "e").await;
                assert_eq!(Value::Object(node), first);
                assert_eq!(updated_column(&db, "e").await, before);
            },
        )
        .await;
    }

    /// SDK-1828 N2/N5/N7: cognify no longer writes `is_a`, `metadata.chunk_id`
    /// or `metadata.original_node_id` on an entity, and ranks it `0` where it
    /// ranked it `3`. An entity stored before then still holds the old
    /// values, and a new copy without them is still the same node: the stored
    /// row, its first description included, is kept.
    #[tokio::test]
    async fn an_entity_stored_with_its_old_properties_is_kept() {
        with_adapter(
            "an_entity_stored_with_its_old_properties_is_kept",
            |db| async move {
                let mut old = entity("e", json!("Alice, an engineer."), 1);
                old.as_object_mut()
                    .unwrap()
                    .insert("topological_rank".into(), json!(3));
                db.add_nodes_raw(vec![old.clone()]).await.unwrap();
                let before = updated_column(&db, "e").await;

                let mut new = entity("e", json!("Alice, who lives in Paris."), 2);
                let props = new.as_object_mut().unwrap();
                props.insert("topological_rank".into(), json!(0));
                props.remove("is_a");
                let metadata = props["metadata"].as_object_mut().unwrap();
                metadata.remove("chunk_id");
                metadata.remove("original_node_id");
                // SDK-1828 N3: a new copy carries Python's identity fields.
                metadata.insert("identity_fields".into(), json!(["name"]));
                db.add_nodes_raw(vec![new]).await.unwrap();

                assert_eq!(Value::Object(stored(&db, "e").await), old);
                assert_eq!(updated_column(&db, "e").await, before);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn an_empty_first_description_is_replaced() {
        with_adapter("an_empty_first_description_is_replaced", |db| async move {
            // Missing, JSON null and "" are empty: a real description replaces
            // each, and the rewrite stores the incoming node whole.
            let mut missing = entity("missing", Value::Null, 1);
            missing.as_object_mut().unwrap().remove("description");
            db.add_nodes_raw(vec![
                missing,
                entity("null", Value::Null, 1),
                entity("empty", json!(""), 1),
            ])
            .await
            .unwrap();
            for id in ["missing", "null", "empty"] {
                let incoming = entity(id, json!("A real one."), 2);
                db.add_nodes_raw(vec![incoming.clone()]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, id).await), incoming, "{id}");
            }

            // An empty incoming description replaces nothing, whatever its
            // form; a description of spaces is a real one, on either side.
            db.add_nodes_raw(vec![entity("kept", json!("Kept."), 1)])
                .await
                .unwrap();
            let mut missing = entity("kept", Value::Null, 2);
            missing.as_object_mut().unwrap().remove("description");
            for incoming in [
                missing,
                entity("kept", Value::Null, 3),
                entity("kept", json!(""), 4),
            ] {
                db.add_nodes_raw(vec![incoming]).await.unwrap();
                assert_eq!(stored(&db, "kept").await["description"], json!("Kept."));
            }
            db.add_nodes_raw(vec![entity("blank", json!("  "), 1)])
                .await
                .unwrap();
            db.add_nodes_raw(vec![entity("blank", json!("Real."), 2)])
                .await
                .unwrap();
            assert_eq!(stored(&db, "blank").await["description"], json!("  "));
        })
        .await;
    }

    #[tokio::test]
    async fn a_content_change_rewrites_the_whole_node() {
        with_adapter(
            "a_content_change_rewrites_the_whole_node",
            |db| async move {
                db.add_nodes_raw(vec![
                    entity("weight", json!("First."), 1),
                    entity("named", json!("First."), 1),
                ])
                .await
                .unwrap();

                // A property that is content (here the importance weight) differs:
                // the incoming node is stored whole, its description included.
                let mut weight = entity("weight", json!("Second."), 2);
                weight["importance_weight"] = json!(0.9);
                db.add_nodes_raw(vec![weight.clone()]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "weight").await), weight);

                // Only the per-document metadata keys (`chunk_id`,
                // `original_node_id`, `original_name`) are left out: any other
                // metadata key is content.
                let mut metadata = entity("weight", json!("Third."), 3);
                metadata["importance_weight"] = json!(0.9);
                metadata["metadata"]["index_fields"] = json!(["name", "description"]);
                db.add_nodes_raw(vec![metadata.clone()]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "weight").await), metadata);

                // So does the name column.
                let mut named = entity("named", json!("Second."), 2);
                named["name"] = json!("Renamed");
                db.add_nodes_raw(vec![named.clone()]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "named").await), named);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn other_types_compare_their_description_but_not_their_stamps() {
        with_adapter(
            "other_types_compare_their_description_but_not_their_stamps",
            |db| async move {
                let node = |description: &str, run: i64| {
                    let mut node = entity("t", json!(description), run);
                    node["type"] = json!("EntityType");
                    node
                };
                let first = node("A type.", 1);
                db.add_nodes_raw(vec![first.clone()]).await.unwrap();

                // Only the timestamps and source stamps differ (`relations`,
                // `is_a` and every metadata key are content on a type that is
                // not `Entity`, so they stay the same): the stored row is kept.
                let same_content = |mut node: Value| {
                    for key in ["relations", "is_a", "metadata"] {
                        node[key] = first[key].clone();
                    }
                    node
                };
                db.add_nodes_raw(vec![same_content(node("A type.", 2))])
                    .await
                    .unwrap();
                assert_eq!(Value::Object(stored(&db, "t").await), first);

                // On a type other than `Entity` the description is content.
                let described = same_content(node("Another description.", 3));
                db.add_nodes_raw(vec![described.clone()]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "t").await), described);

                // And so is a per-document metadata key.
                let mut chunk = described.clone();
                chunk["metadata"]["chunk_id"] = json!("another chunk");
                db.add_nodes_raw(vec![chunk.clone()]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "t").await), chunk);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn per_dataset_and_ontology_spellings_are_not_content() {
        with_adapter(
            "per_dataset_and_ontology_spellings_are_not_content",
            |db| async move {
                let node_set = json!({"id": "ns-1", "name": "crm", "type": "NodeSet"});
                let copy = |description: &str, run: i64, dataset: &str, spelling: &str| {
                    let mut node = entity("e", json!(description), run);
                    node["belongs_to_set"] = json!([dataset, node_set.clone()]);
                    node["metadata"]["original_name"] = json!(spelling);
                    node
                };
                let first = copy(
                    "First.",
                    1,
                    "0b6c3a6e-1b2c-4d5e-8f90-123456789abc",
                    "techcorp",
                );
                db.add_nodes_raw(vec![first.clone()]).await.unwrap();

                // Another dataset's id (a bare UUID string `DataPoint::new`
                // seeds) and another ontology spelling of the same individual
                // are not content: the stored row is kept whole.
                db.add_nodes_raw(vec![copy(
                    "Second.",
                    2,
                    "6f0e5a1d-2c3b-4a59-9e8d-abcdefabcdef",
                    "tech corp",
                )])
                .await
                .unwrap();
                assert_eq!(Value::Object(stored(&db, "e").await), first);

                // A NodeSet change is content, as in Python: a new NodeSet
                // object, or a bare name that is not a UUID.
                let mut new_set = copy("Third.", 3, "0b6c3a6e-1b2c-4d5e-8f90-123456789abc", "x");
                new_set["belongs_to_set"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"id": "ns-2", "name": "sales", "type": "NodeSet"}));
                db.add_nodes_raw(vec![new_set.clone()]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "e").await), new_set);

                let mut named = new_set.clone();
                named["description"] = json!("Fourth.");
                named["belongs_to_set"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!("support"));
                db.add_nodes_raw(vec![named.clone()]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "e").await), named);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn an_ontology_placeholder_takes_the_first_real_description() {
        with_adapter(
            "an_ontology_placeholder_takes_the_first_real_description",
            |db| async move {
                // The placeholder an ontology lookup writes: `ontology_valid`,
                // its name as its description, no `original_name`.
                let mut placeholder = entity("p", json!("name of p"), 1);
                placeholder["ontology_valid"] = json!(true);
                placeholder["metadata"] = json!({"index_fields": ["name"]});
                placeholder.as_object_mut().unwrap().remove("is_a");
                db.add_nodes_raw(vec![placeholder.clone()]).await.unwrap();

                // Another placeholder copy changes nothing.
                let mut again = placeholder.clone();
                again["source_pipeline"] = json!("pipeline-2");
                db.add_nodes_raw(vec![again]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "p").await), placeholder);

                // The first real extraction replaces it whole.
                let mut real = entity("p", json!("A real description."), 2);
                real["ontology_valid"] = json!(true);
                real["metadata"]["original_name"] = json!("p");
                db.add_nodes_raw(vec![real.clone()]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "p").await), real);

                // From then on the first real description is kept.
                let mut later = entity("p", json!("A later description."), 3);
                later["ontology_valid"] = json!(true);
                later["metadata"]["original_name"] = json!("pee");
                db.add_nodes_raw(vec![later]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "p").await), real);

                // A description equal to the name is a real one on an entity
                // no ontology validated.
                let mut plain = entity("q", json!("name of q"), 1);
                plain["ontology_valid"] = json!(false);
                db.add_nodes_raw(vec![plain.clone()]).await.unwrap();
                let mut described = entity("q", json!("Described."), 2);
                described["ontology_valid"] = json!(false);
                db.add_nodes_raw(vec![described]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "q").await), plain);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn a_metadata_that_is_not_an_object_is_compared_whole() {
        with_adapter(
            "a_metadata_that_is_not_an_object_is_compared_whole",
            |db| async move {
                // A JSON array `metadata` (a raw node's own shape) must not make
                // the comparison raise: it is compared as it is.
                let mut first = entity("a", json!("First."), 1);
                first["metadata"] = json!(["a"]);
                first["belongs_to_set"] = json!("not an array");
                db.add_nodes_raw(vec![first.clone()]).await.unwrap();
                let mut same = entity("a", json!("Second."), 2);
                same["metadata"] = json!(["a"]);
                same["belongs_to_set"] = json!("not an array");
                db.add_nodes_raw(vec![same]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "a").await), first);

                let mut changed = entity("a", json!("Third."), 3);
                changed["metadata"] = json!(["b"]);
                changed["belongs_to_set"] = json!("not an array");
                db.add_nodes_raw(vec![changed.clone()]).await.unwrap();
                assert_eq!(Value::Object(stored(&db, "a").await), changed);
            },
        )
        .await;
    }

    #[tokio::test]
    async fn the_force_path_overwrites() {
        with_adapter("the_force_path_overwrites", |db| async move {
            db.add_nodes_raw(vec![entity("e", json!("First."), 1)])
                .await
                .unwrap();
            let before = updated_column(&db, "e").await;

            let merged = entity("e", json!("Merged."), 2);
            db.replace_nodes_raw(vec![merged.clone()]).await.unwrap();
            assert_eq!(Value::Object(stored(&db, "e").await), merged);
            assert_ne!(updated_column(&db, "e").await, before);

            // The adapter's own property writes take the force path: each
            // changes its property on purpose, a left-out one included.
            db.update_node_property("e", "description", json!("Edited."))
                .await
                .unwrap();
            db.update_node_property("e", "source_pipeline", json!("edited"))
                .await
                .unwrap();
            let node = stored(&db, "e").await;
            assert_eq!(node["description"], json!("Edited."));
            assert_eq!(node["source_pipeline"], json!("edited"));
        })
        .await;
    }
}

/// Postgres only: the stored `edge_type_point` column (SDK-2041). The shared
/// cases check the lookup's answers; these check that the column itself is
/// never trusted when stale: rows from before the migration and rows another
/// writer inserts read `NULL` and are computed and filled in, and the trigger
/// clears a point another writer's `edge_text` change would leave stale.
mod edge_type_point {
    use super::temp_db;
    use cognee_graph::{GraphDBTrait, PgGraphAdapter};
    use cognee_models::EdgeType;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
    use serde_json::json;
    use std::borrow::Cow;
    use std::collections::{HashMap, HashSet};

    async fn with_adapter<F, Fut>(name: &str, body: F)
    where
        F: FnOnce(PgGraphAdapter) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let Some(tmp) = temp_db().await else {
            eprintln!("PGGRAPH_TEST_URL not set — skipping {name}");
            return;
        };
        let url = tmp.url().to_string();
        let outcome = tokio::spawn(async move {
            let db = PgGraphAdapter::new(&url)
                .await
                .expect("PGGRAPH_TEST_URL is set, so the adapter must connect and migrate");
            body(db).await;
        })
        .await;
        tmp.cleanup().await;
        if let Err(join_err) = outcome {
            assert!(
                join_err.is_panic(),
                "the case task was cancelled: {join_err}"
            );
            std::panic::resume_unwind(join_err.into_panic());
        }
    }

    async fn exec(db: &PgGraphAdapter, sql: &str) {
        db.connection()
            .execute(Statement::from_string(DatabaseBackend::Postgres, sql))
            .await
            .unwrap();
    }

    /// `relationship_name -> edge_type_point` (NULL as `None`), all edges.
    async fn stored_points(db: &PgGraphAdapter) -> HashMap<String, Option<String>> {
        db.connection()
            .query_all(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT relationship_name, edge_type_point::text AS p FROM graph_edge",
            ))
            .await
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row.try_get::<String>("", "relationship_name").unwrap(),
                    row.try_get::<Option<String>>("", "p").unwrap(),
                )
            })
            .collect()
    }

    fn point(text: &str) -> uuid::Uuid {
        EdgeType::deterministic_id(text)
    }

    #[tokio::test]
    async fn unknown_points_are_computed_and_filled_in() {
        with_adapter(
            "unknown_points_are_computed_and_filled_in",
            |db| async move {
                db.add_nodes_raw(vec![
                    json!({"id": "a", "name": "a", "type": "T"}),
                    json!({"id": "b", "name": "b", "type": "T"}),
                ])
                .await
                .unwrap();
                db.add_edges(&[(
                    "a".into(),
                    "b".into(),
                    "knows".into(),
                    HashMap::from([(Cow::Borrowed("edge_text"), json!("A knows B."))]),
                )])
                .await
                .unwrap();
                assert_eq!(
                    stored_points(&db).await["knows"],
                    Some(point("a knows b.").to_string()),
                    "add_edges stores the point"
                );

                // A row from before the migration, and rows a writer that does
                // not know the column inserts (Python's adapter): NULL points.
                exec(&db, "UPDATE graph_edge SET edge_type_point = NULL").await;
                exec(
                    &db,
                    "INSERT INTO graph_edge (source_id, target_id, relationship_name, properties) \
                 VALUES ('b', 'a', 'works at', '{}'), \
                        ('a', 'a', ' ', '{\"edge_text\": 7}'), \
                        ('b', 'b', 'said', '{\"edge_text\": \"  Hello.  \"}')",
                )
                .await;

                let asked: Vec<String> = ["A KNOWS B.", "works_at", "hello.", "said", "ghost"]
                    .iter()
                    .map(|t| t.to_string())
                    .collect();
                let expected =
                    HashSet::from([point("a knows b."), point("works_at"), point("hello.")]);
                for _ in 0..2 {
                    let got = db.find_edge_type_points_in_use(&asked).await.unwrap();
                    assert_eq!(got, expected);
                    assert_eq!(
                        got,
                        cognee_graph::default_edge_type_points_in_use(&db, &asked)
                            .await
                            .unwrap()
                    );
                }
                let stored = stored_points(&db).await;
                assert_eq!(stored["knows"], Some(point("a knows b.").to_string()));
                assert_eq!(stored["works at"], Some(point("works_at").to_string()));
                assert_eq!(stored["said"], Some(point("hello.").to_string()));
                assert_eq!(
                    stored[" "],
                    Some(uuid::Uuid::nil().to_string()),
                    "an edge with no point stores the nil UUID"
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn an_edge_text_change_by_another_writer_clears_the_point() {
        with_adapter(
            "an_edge_text_change_by_another_writer_clears_the_point",
            |db| async move {
                db.add_nodes_raw(vec![
                    json!({"id": "a", "name": "a", "type": "T"}),
                    json!({"id": "b", "name": "b", "type": "T"}),
                ])
                .await
                .unwrap();
                db.add_edges(&[(
                    "a".into(),
                    "b".into(),
                    "knows".into(),
                    HashMap::from([(Cow::Borrowed("edge_text"), json!("Old text."))]),
                )])
                .await
                .unwrap();

                // A property update that leaves the text keeps the point.
                exec(
                    &db,
                    "UPDATE graph_edge SET properties = properties || '{\"feedback_weight\": 0.2}'",
                )
                .await;
                assert_eq!(
                    stored_points(&db).await["knows"],
                    Some(point("old text.").to_string())
                );

                // A writer that rewrites the text and not the point: cleared.
                exec(
                    &db,
                    "UPDATE graph_edge SET properties = '{\"edge_text\": \"New text.\"}'",
                )
                .await;
                assert_eq!(stored_points(&db).await["knows"], None);
                let asked = vec!["old text.".to_string(), "new text.".to_string()];
                assert_eq!(
                    db.find_edge_type_points_in_use(&asked).await.unwrap(),
                    HashSet::from([point("new text.")])
                );
                assert_eq!(
                    stored_points(&db).await["knows"],
                    Some(point("new text.").to_string())
                );
            },
        )
        .await;
    }

    /// The lookup reads the asked points through the index, not by scanning
    /// `graph_edge`, once no point is unknown.
    #[tokio::test]
    async fn the_lookup_uses_the_index() {
        with_adapter("the_lookup_uses_the_index", |db| async move {
            let nodes = (0..200)
                .map(|i| json!({"id": format!("n{i}"), "name": "n", "type": "T"}))
                .collect();
            db.add_nodes_raw(nodes).await.unwrap();
            let edges: Vec<cognee_graph::EdgeData> = (0..2000)
                .map(|i| {
                    (
                        format!("n{}", i % 200),
                        format!("n{}", (i * 7 + 1) % 200),
                        format!("rel_{i}"),
                        HashMap::from([(Cow::Borrowed("edge_text"), json!(format!("Text {i}.")))]),
                    )
                })
                .collect();
            db.add_edges(&edges).await.unwrap();
            exec(&db, "ANALYZE graph_edge").await;
            let plan: Vec<String> = db
                .connection()
                .query_all(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "EXPLAIN SELECT DISTINCT edge_type_point::text AS point FROM graph_edge \
                     WHERE edge_type_point = ANY($1::uuid[])",
                    [vec![point("text 1.").to_string()].into()],
                ))
                .await
                .unwrap()
                .iter()
                .map(|row| row.try_get_by_index::<String>(0).unwrap())
                .collect();
            let plan = plan.join("\n");
            assert!(plan.contains("idx_graph_edge_type_point"), "{plan}");
            assert!(!plan.contains("Seq Scan"), "{plan}");
        })
        .await;
    }

    /// Timing of the lookup on 300k cognify-shaped edges, against the
    /// full-graph default, and of the one-time fill a store migrated from
    /// before the column pays on its first lookup (SDK-2041). Ignored: it
    /// prints the timings rather than asserting them. Run with
    /// `PGGRAPH_TEST_URL=… cargo test -p cognee-graph --features postgres
    /// --test pg_graph_integration edge_type_points_timing -- --ignored
    /// --nocapture`.
    #[tokio::test]
    #[ignore = "timing check: prints the timings, does not assert them"]
    async fn edge_type_points_timing_on_a_large_graph() {
        with_adapter(
            "edge_type_points_timing_on_a_large_graph",
            |db| async move {
                use std::time::Instant;
                const NODES: usize = 60_000;
                const EDGES_PER_NODE: usize = 5;
                let nodes = (0..NODES)
                    .map(|i| json!({"id": format!("n{i}"), "name": "entity", "type": "Entity"}))
                    .collect();
                db.add_nodes_raw(nodes).await.unwrap();
                let sentence = |i: usize, k: usize| {
                    format!(
                        "Entity {i} is related to entity {} through relation {k}.",
                        (i + k * 7) % NODES
                    )
                };
                let mut edges: Vec<cognee_graph::EdgeData> = Vec::new();
                for i in 0..NODES {
                    for k in 1..=EDGES_PER_NODE {
                        edges.push((
                            format!("n{i}"),
                            format!("n{}", (i + k * 7) % NODES),
                            format!("relation_{k}"),
                            HashMap::from([
                                (Cow::Borrowed("edge_text"), json!(sentence(i, k))),
                                (Cow::Borrowed("source_node_id"), json!(format!("n{i}"))),
                            ]),
                        ));
                    }
                }
                let edge_count = edges.len();
                db.add_edges(&edges).await.unwrap();
                exec(&db, "ANALYZE graph_edge").await;
                let asked: Vec<String> = (0..50)
                    .map(|i| sentence(i, 1))
                    .chain((0..10).map(|i| format!("gone {i}")))
                    .collect();

                let started = Instant::now();
                let native = db.find_edge_type_points_in_use(&asked).await.unwrap();
                let native_time = started.elapsed();
                let started = Instant::now();
                let default = cognee_graph::default_edge_type_points_in_use(&db, &asked)
                    .await
                    .unwrap();
                let default_time = started.elapsed();
                assert_eq!(native, default);

                exec(&db, "UPDATE graph_edge SET edge_type_point = NULL").await;
                let started = Instant::now();
                let filled = db.find_edge_type_points_in_use(&asked).await.unwrap();
                let fill_time = started.elapsed();
                assert_eq!(filled, default);
                exec(&db, "VACUUM ANALYZE graph_edge").await;
                let started = Instant::now();
                db.find_edge_type_points_in_use(&asked).await.unwrap();
                let after_fill_time = started.elapsed();
                println!(
                    "{edge_count} edges, {} asked, {} in use: stored points {native_time:?}, \
                 default {default_time:?}; first lookup filling every point {fill_time:?}, \
                 then {after_fill_time:?}",
                    asked.len(),
                    native.len()
                );
            },
        )
        .await;
    }
}
