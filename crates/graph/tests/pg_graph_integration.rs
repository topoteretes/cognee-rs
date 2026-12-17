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
// The hub reads hybrid search bounds a hub with (SDK-2075).
pggraph_test!(test_count_relations_matches_default);
pggraph_test!(test_get_edges_between_matches_default);
pggraph_test!(test_get_neighborhood_by_edge_types_matches_default);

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
            .query_one_raw(Statement::from_sql_and_values(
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

/// `count_relations` reads no more than about `at_most` index entries per
/// endpoint probe, whatever the hub's degree, in the planner states where
/// Postgres plans that probe as a bitmap scan (SDK-2126).
///
/// A bitmap index scan collects every entry of the hub before the `LIMIT`
/// above it applies. Postgres picks one on a `graph_edge` that was never
/// analysed, and on one that was analysed but not vacuumed, already for a hub
/// of a few thousand edges; after `VACUUM ANALYZE` it picks the bounded
/// index-only scan by itself, so that state proves nothing and is not run.
///
/// The read is measured where the adapter ran it: `graph_edge`'s
/// `idx_tup_read` (all its indexes) plus `seq_tup_read`, before and after,
/// so a plan that dodged the index for a sequential scan is counted too.
/// Statistics are flushed by the reading backend, so each side is taken only
/// once every other backend on the database has exited — `close()` ends them,
/// and a backend flushes its counters on exit — and the counter has stopped
/// moving.
mod hub_reads {
    use super::temp_db;
    use cognee_graph::{GraphDBTrait, PgGraphAdapter};
    use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseBackend, Statement};
    use std::time::{Duration, Instant};

    /// Each hub's degree: far above [`AT_MOST`], so a read of the whole hub
    /// cannot pass for a bounded one.
    const HUB_EDGES: usize = 3000;
    /// Edges between other nodes, so the hubs are not the whole table.
    const FILLER_EDGES: usize = 2000;
    const AT_MOST: usize = 100;

    /// Edges of the dense first batch of [`PlannerState::StaleStatistics`],
    /// from [`DENSE_SOURCES`] sources to [`DENSE_TARGETS`] targets: both
    /// counts under 10% of the batch, so `ANALYZE` stores them as absolute
    /// `n_distinct` values that do not grow with the table.
    const DENSE_EDGES: usize = 2000;
    const DENSE_SOURCES: usize = 20;
    const DENSE_TARGETS: usize = 100;

    #[derive(Clone, Copy, Debug)]
    enum PlannerState {
        NeverAnalysed,
        AnalysedNotVacuumed,
        /// Analysed after a small dense first batch, then loaded with the
        /// hubs and filler and not analysed again: the planner costs each
        /// probe at about `edges / DENSE_SOURCES` matching rows, and with
        /// bitmap scans off it stops a sequential scan at the `LIMIT`, which
        /// reads the whole table for `n1` (SDK-2126).
        StaleStatistics,
    }

    #[derive(Clone, Copy, Debug)]
    enum Pool {
        /// [`PgGraphAdapter::new`]: `plan_cache_mode` comes as a connection option.
        Own,
        /// [`PgGraphAdapter::from_connection`]: every setting comes per statement.
        CallerOwned,
    }

    /// An in-hub `hub_in` and an out-hub `hub_out` of [`HUB_EDGES`] edges each,
    /// plus filler, inserted in random order, with autovacuum off for the table
    /// so the planner state is the one the case set up.
    async fn load(url: &str, state: PlannerState) {
        let conn = Database::connect(url).await.unwrap();
        let nodes = HUB_EDGES.max(FILLER_EDGES) + 50;
        for sql in [
            "ALTER TABLE graph_edge SET (autovacuum_enabled = false)".to_string(),
            "ALTER TABLE graph_node SET (autovacuum_enabled = false)".to_string(),
            format!(
                "INSERT INTO graph_node (id) SELECT 'n' || g FROM generate_series(1, {nodes}) g"
            ),
            "INSERT INTO graph_node (id) VALUES ('hub_in'), ('hub_out')".to_string(),
        ] {
            conn.execute_unprepared(&sql).await.unwrap();
        }
        if let PlannerState::StaleStatistics = state {
            // Between nodes past the filler's sources, so no edge of `n1`, the
            // one low-degree id probed, is added.
            let first = FILLER_EDGES + 1;
            conn.execute_unprepared(&format!(
                "INSERT INTO graph_edge (source_id, target_id, relationship_name) \
                 SELECT 'n' || ({first} + g % {DENSE_SOURCES}), \
                        'n' || ({first} + {DENSE_SOURCES} + g % {DENSE_TARGETS}), \
                        'dense' || g \
                 FROM generate_series(1, {DENSE_EDGES}) g ORDER BY random()"
            ))
            .await
            .unwrap();
            conn.execute_unprepared("ANALYZE graph_edge").await.unwrap();
        }
        for sql in [format!(
            "INSERT INTO graph_edge (source_id, target_id, relationship_name) \
                 SELECT s, t, r FROM ( \
                     SELECT 'n' || g AS s, 'hub_in' AS t, 'related_to' AS r \
                       FROM generate_series(1, {HUB_EDGES}) g \
                     UNION ALL SELECT 'hub_out', 'n' || g, 'related_to' \
                       FROM generate_series(1, {HUB_EDGES}) g \
                     UNION ALL SELECT 'n' || g, 'n' || ({nodes} - g % 50), 'filler' \
                       FROM generate_series(1, {FILLER_EDGES}) g) edges \
                 ORDER BY random()"
        )] {
            conn.execute_unprepared(&sql).await.unwrap();
        }
        if let PlannerState::AnalysedNotVacuumed = state {
            conn.execute_unprepared("ANALYZE graph_edge").await.unwrap();
            conn.execute_unprepared("ANALYZE graph_node").await.unwrap();
        }
        let never_analysed: bool = conn
            .query_one_raw(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT reltuples < 0 AS never FROM pg_class WHERE oid = 'graph_edge'::regclass",
            ))
            .await
            .unwrap()
            .expect("one row")
            .try_get("", "never")
            .unwrap();
        assert_eq!(
            never_analysed,
            matches!(state, PlannerState::NeverAnalysed),
            "the table must be in the planner state the case is about"
        );
        if let PlannerState::StaleStatistics = state {
            let analysed_rows: f32 = conn
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::Postgres,
                    "SELECT reltuples FROM pg_class WHERE oid = 'graph_edge'::regclass",
                ))
                .await
                .unwrap()
                .expect("one row")
                .try_get("", "reltuples")
                .unwrap();
            assert_eq!(
                analysed_rows, DENSE_EDGES as f32,
                "the statistics must be the dense batch's alone"
            );
        }
        conn.close().await.unwrap();
    }

    /// Tuples of `graph_edge` read so far, through any of its indexes or a
    /// sequential scan, once no other backend on the database is left to
    /// flush more and the counter has held still for three reads in a row.
    async fn settled_edge_reads(observer: &sea_orm::DatabaseConnection) -> i64 {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut last: Option<i64> = None;
        let mut steady = 0;
        loop {
            let row = observer
                .query_one_raw(Statement::from_string(
                    DatabaseBackend::Postgres,
                    "SELECT (SELECT count(*) FROM pg_stat_activity \
                             WHERE datname = current_database() AND pid <> pg_backend_pid()) \
                              AS others, \
                            (SELECT COALESCE(sum(idx_tup_read), 0) FROM pg_stat_user_indexes \
                             WHERE relname = 'graph_edge')::bigint \
                          + (SELECT COALESCE(sum(seq_tup_read), 0) FROM pg_stat_user_tables \
                             WHERE relname = 'graph_edge')::bigint AS reads",
                ))
                .await
                .unwrap()
                .expect("one row");
            let others: i64 = row.try_get("", "others").unwrap();
            let reads: i64 = row.try_get("", "reads").unwrap();
            if others == 0 && last == Some(reads) {
                steady += 1;
                if steady >= 2 {
                    return reads;
                }
            } else {
                steady = 0;
            }
            last = Some(reads);
            assert!(
                Instant::now() < deadline,
                "the statistics never settled ({others} other backends, {reads} reads)"
            );
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    async fn run(name: &str, state: PlannerState, pool: Pool) {
        let Some(tmp) = temp_db().await else {
            eprintln!("PGGRAPH_TEST_URL not set — skipping {name}");
            return;
        };
        let url = tmp.url().to_string();
        let outcome = tokio::spawn(async move {
            PgGraphAdapter::new(&url)
                .await
                .expect("PGGRAPH_TEST_URL is set, so the adapter must connect and migrate")
                .close()
                .await
                .unwrap();
            load(&url, state).await;

            let mut opts = ConnectOptions::new(url.clone());
            opts.max_connections(1);
            let observer = Database::connect(opts).await.unwrap();
            let before = settled_edge_reads(&observer).await;

            let ids = ["hub_in", "hub_out", "n1"].map(String::from);
            let counts = match pool {
                Pool::Own => {
                    let db = PgGraphAdapter::new(&url).await.unwrap();
                    let counts = db.count_relations(&ids, AT_MOST).await.unwrap();
                    db.close().await.unwrap();
                    counts
                }
                Pool::CallerOwned => {
                    let caller_pool = Database::connect(&url).await.unwrap();
                    let db = PgGraphAdapter::from_connection(caller_pool.clone())
                        .await
                        .unwrap();
                    let counts = db.count_relations(&ids, AT_MOST).await.unwrap();
                    drop(db);
                    caller_pool.close().await.unwrap();
                    counts
                }
            };
            // n1: an edge into the in-hub, one from the out-hub, one filler.
            assert_eq!(counts["hub_in"], AT_MOST);
            assert_eq!(counts["hub_out"], AT_MOST);
            assert_eq!(counts["n1"], 3);

            let read = settled_edge_reads(&observer).await - before;
            observer.close().await.unwrap();
            eprintln!("{state:?}, {pool:?}: count_relations read {read} graph_edge entries");
            assert!(
                read > 0,
                "no read of graph_edge was counted, so the measurement saw nothing"
            );
            // One `at_most` probe per hub side that has edges, plus n1's three.
            // A bitmap probe reads both hubs whole: 2 * HUB_EDGES.
            assert!(
                read <= (4 * AT_MOST) as i64,
                "{state:?}, {pool:?}: count_relations read {read} graph_edge entries \
                 for two hubs of {HUB_EDGES} edges at at_most = {AT_MOST}; a bounded \
                 probe reads about {AT_MOST} per hub"
            );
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

    #[tokio::test]
    async fn count_relations_is_bounded_on_a_never_analysed_table() {
        run(
            "count_relations_is_bounded_on_a_never_analysed_table",
            PlannerState::NeverAnalysed,
            Pool::Own,
        )
        .await;
    }

    #[tokio::test]
    async fn count_relations_is_bounded_on_an_unvacuumed_table() {
        run(
            "count_relations_is_bounded_on_an_unvacuumed_table",
            PlannerState::AnalysedNotVacuumed,
            Pool::Own,
        )
        .await;
    }

    #[tokio::test]
    async fn count_relations_is_bounded_under_stale_statistics() {
        run(
            "count_relations_is_bounded_under_stale_statistics",
            PlannerState::StaleStatistics,
            Pool::Own,
        )
        .await;
    }

    #[tokio::test]
    async fn count_relations_is_bounded_on_a_never_analysed_table_from_connection() {
        run(
            "count_relations_is_bounded_on_a_never_analysed_table_from_connection",
            PlannerState::NeverAnalysed,
            Pool::CallerOwned,
        )
        .await;
    }

    #[tokio::test]
    async fn count_relations_is_bounded_on_an_unvacuumed_table_from_connection() {
        run(
            "count_relations_is_bounded_on_an_unvacuumed_table_from_connection",
            PlannerState::AnalysedNotVacuumed,
            Pool::CallerOwned,
        )
        .await;
    }

    #[tokio::test]
    async fn count_relations_is_bounded_under_stale_statistics_from_connection() {
        run(
            "count_relations_is_bounded_under_stale_statistics_from_connection",
            PlannerState::StaleStatistics,
            Pool::CallerOwned,
        )
        .await;
    }
}
