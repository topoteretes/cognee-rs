//! Built-in graph database factories: ladybug/kuzu (embedded), Postgres, and mock.
//!
//! Every item here lives behind a graph-backend feature, so the imports are
//! gated too — otherwise a build with neither `ladybug` nor `pggraph` (e.g. a
//! consumer depending on this crate with `default-features = false`) would warn
//! on unused imports and fail under `-D warnings`.

// Only the ladybug factory touches the filesystem (it creates the graph file's
// parent directory); the Postgres factory consumes a resolved URL. Gating this on
// `pggraph` too warned on a `pggraph`-without-`ladybug` build.
#[cfg(feature = "ladybug")]
use std::path::Path;
#[cfg(any(feature = "ladybug", feature = "pggraph", feature = "testing"))]
use std::sync::Arc;

#[cfg(any(feature = "ladybug", feature = "pggraph", feature = "testing"))]
use async_trait::async_trait;
#[cfg(any(feature = "ladybug", feature = "pggraph", feature = "testing"))]
use cognee_graph::GraphDBTrait;

#[cfg(any(feature = "ladybug", feature = "pggraph", feature = "testing"))]
use crate::context::BackendBuildContext;
#[cfg(any(feature = "ladybug", feature = "pggraph", feature = "testing"))]
use crate::error::ComponentError;
#[cfg(any(feature = "ladybug", feature = "pggraph", feature = "testing"))]
use crate::traits::GraphDbFactory;

/// Embedded ladybug/kuzu graph backend, stored at a local file path.
#[cfg(feature = "ladybug")]
pub struct LadybugGraphFactory {
    provider: &'static str,
}

#[cfg(feature = "ladybug")]
impl LadybugGraphFactory {
    /// Construct a factory registered under `provider` (`"ladybug"` or `"kuzu"`).
    pub fn new(provider: &'static str) -> Self {
        Self { provider }
    }
}

/// The shared Ladybug store the `ladybug` / `kuzu` factory opens for `ctx`:
/// `graph.file_path`, or `<system root>/graph` when that is empty. A leading
/// `~` is left for [`cognee_graph::resolve_store_path`].
#[cfg(feature = "ladybug")]
pub fn ladybug_graph_path(ctx: &BackendBuildContext) -> String {
    if ctx.graph_file_path.is_empty() {
        format!("{}/graph", ctx.system_root_directory.display())
    } else {
        ctx.graph_file_path.clone()
    }
}

#[cfg(feature = "ladybug")]
#[async_trait]
impl GraphDbFactory for LadybugGraphFactory {
    fn provider(&self) -> &str {
        self.provider
    }

    /// Only what the adapter reads: the store file (`graph.file_path`, or
    /// the system root's `graph` when that is empty, canonicalized) and the
    /// `graph.ladybug.*` options. One family for `ladybug` and `kuzu`, which
    /// open the same file the same way. Any other `graph.*` key, the Postgres
    /// URL, or the system root next to an explicit path keeps the engine.
    fn store_fingerprint(&self, ctx: &BackendBuildContext) -> String {
        let location = match cognee_graph::resolve_store_path(&ladybug_graph_path(ctx)) {
            Ok(path) => crate::store_location(&path),
            // The build fails the same way; any stable value does.
            Err(error) => format!("unresolved: {error}"),
        };
        crate::embedded_store_inputs(
            "ladybug",
            &location,
            &crate::own_section_values(ctx, &self.config_sections()),
        )
    }

    fn config_sections(&self) -> Vec<&'static cognee_config_core::SectionSchema> {
        vec![<cognee_graph::LadybugConfig as cognee_config_core::ConfigSection>::schema()]
    }

    async fn build(
        &self,
        ctx: &BackendBuildContext,
    ) -> Result<Arc<dyn GraphDBTrait>, ComponentError> {
        let config: cognee_graph::LadybugConfig = ctx.section();
        // Expand a leading `~` here too, so the directory below is created
        // where lbug will open the store, not as a literal `./~`.
        let graph_path = cognee_graph::resolve_store_path(&ladybug_graph_path(ctx))
            .map_err(|e| ComponentError::from_graph_db("initialization failed", e))?;

        if let Some(parent) = Path::new(&graph_path).parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ComponentError::GraphDb(format!("create_dir_all({}): {e}", parent.display()))
            })?;
        }

        let graph_db = cognee_graph::LadybugAdapter::with_options(&graph_path, (&config).into())
            .await
            .map_err(|e| ComponentError::from_graph_db("initialization failed", e))?;
        graph_db
            .initialize()
            .await
            .map_err(|e| ComponentError::GraphDb(format!("schema initialization failed: {e}")))?;
        Ok(Arc::new(graph_db))
    }
}

/// Postgres-backed graph store. Consumes the caller-resolved
/// [`BackendBuildContext::graph_postgres_url`].
#[cfg(feature = "pggraph")]
pub struct PgGraphFactory {
    provider: &'static str,
}

#[cfg(feature = "pggraph")]
impl PgGraphFactory {
    /// Construct a factory registered under `provider` (`"postgres"` or
    /// `"postgresql"`).
    pub fn new(provider: &'static str) -> Self {
        Self { provider }
    }
}

#[cfg(feature = "pggraph")]
#[async_trait]
impl GraphDbFactory for PgGraphFactory {
    fn provider(&self) -> &str {
        self.provider
    }

    fn store_fingerprint(&self, ctx: &BackendBuildContext) -> String {
        crate::graph_store_inputs(ctx, &self.config_sections())
    }

    async fn build(
        &self,
        ctx: &BackendBuildContext,
    ) -> Result<Arc<dyn GraphDBTrait>, ComponentError> {
        let url = match ctx.graph_postgres_url.as_ref() {
            Some(Ok(url)) => url,
            // Resolution failed — restate the specific cause (e.g. "Missing
            // required Postgres graph credentials") in the returned error, so
            // SDK users without a tracing subscriber still see it.
            Some(Err(cause)) => return Err(ComponentError::Config(cause.clone())),
            None => {
                return Err(ComponentError::Config(
                    "graph_database_provider=postgres requires a resolved Postgres URL".into(),
                ));
            }
        };
        let adapter = cognee_graph::PgGraphAdapter::new(url)
            .await
            .map_err(|e| ComponentError::GraphDb(format!("pggraph init failed: {e}")))?;
        Ok(Arc::new(adapter))
    }
}

/// In-memory mock graph backend for tests / provider-free local dev.
#[cfg(feature = "testing")]
pub struct MockGraphFactory;

#[cfg(feature = "testing")]
#[async_trait]
impl GraphDbFactory for MockGraphFactory {
    fn provider(&self) -> &str {
        "mock"
    }

    fn store_fingerprint(&self, ctx: &BackendBuildContext) -> String {
        crate::graph_store_inputs(ctx, &self.config_sections())
    }

    async fn build(
        &self,
        _ctx: &BackendBuildContext,
    ) -> Result<Arc<dyn GraphDBTrait>, ComponentError> {
        Ok(Arc::new(cognee_graph::MockGraphDB::new()))
    }
}

#[cfg(all(test, feature = "ladybug"))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use crate::registry::tests::test_ctx;

    /// The factory passes `graph.ladybug.allow_unsafe_legacy_store` through:
    /// a storage-version-40 store is refused before opening by default and
    /// opens with the override (SDK-1694 O12).
    #[tokio::test]
    async fn the_factory_refuses_a_version_40_store_unless_overridden() {
        let root = tempfile::tempdir().unwrap();
        let graph = root.path().join("graph");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../graph/tests/fixtures/ladybug/lbug-0.14.1-clean.lbug"),
            &graph,
        )
        .unwrap();
        let mut ctx = test_ctx();
        ctx.system_root_directory = root.path().to_path_buf();
        let factory = LadybugGraphFactory::new("ladybug");

        let Err(err) = factory.build(&ctx).await else {
            panic!("a version-40 store must be refused by default");
        };
        let message = err.to_string();
        assert!(message.contains("refused before opening"), "{message}");
        assert!(
            message.contains("graph.ladybug.allow_unsafe_legacy_store"),
            "{message}"
        );

        ctx.sections.insert(
            "graph.ladybug.allow_unsafe_legacy_store".to_string(),
            serde_json::json!(true),
        );
        let engine = factory.build(&ctx).await.unwrap();
        engine.close().await.unwrap();
        assert_eq!(
            cognee_graph::read_store_storage_version(&graph),
            Some(cognee_graph::LBUG_STORAGE_VERSION)
        );
    }

    /// A second live engine on one graph file is refused with the typed
    /// `StoreInUse` — not flattened into a `GraphDb` string — so the bindings
    /// can report `STORE_IN_USE`.
    #[tokio::test]
    async fn a_second_live_ladybug_engine_is_store_in_use() {
        let root = tempfile::tempdir().unwrap();
        let mut ctx = test_ctx();
        ctx.system_root_directory = root.path().to_path_buf();
        let factory = LadybugGraphFactory::new("ladybug");

        let first = factory.build(&ctx).await.unwrap();
        let Err(ComponentError::StoreInUse(in_use)) = factory.build(&ctx).await else {
            panic!("a second live engine on the same graph file must be refused");
        };
        // The canonical key (case-folded on a case-insensitive filesystem).
        assert_eq!(
            in_use.path(),
            cognee_utils::store_claim::store_key(&root.path().join("graph"))
        );

        first.close().await.unwrap();
        factory
            .build(&ctx)
            .await
            .expect("free once the first engine is closed");
    }
}
