//! Built-in vector database factories: pgvector, lancedb, brute-force, mock.

use std::sync::Arc;

use async_trait::async_trait;
use cognee_vector::{BruteForceVectorDB, VectorDB};

use crate::context::BackendBuildContext;
use crate::error::ComponentError;
use crate::traits::VectorDbFactory;

/// `vector.collection_dimensions` (`VECTOR_COLLECTION_DIMENSIONS`) from
/// `ctx`, for the stores that apply it. The registry has already refused a
/// malformed value before `build` runs; a direct `build` call is refused the
/// same way.
#[cfg(any(
    feature = "pgvector",
    all(feature = "lancedb", not(target_os = "android"))
))]
fn collection_dimensions(
    ctx: &BackendBuildContext,
) -> Result<cognee_vector::CollectionDimensions, ComponentError> {
    ctx.section::<crate::sections::VectorConfig>()
        .collection_dimensions
        .dimensions()
        .map_err(|error| ComponentError::Config(error.full_message()))
}

/// Postgres + pgvector backend. Consumes the caller-resolved
/// [`BackendBuildContext::vector_postgres_url`].
#[cfg(feature = "pgvector")]
pub struct PgVectorFactory;

#[cfg(feature = "pgvector")]
#[async_trait]
impl VectorDbFactory for PgVectorFactory {
    fn provider(&self) -> &str {
        "pgvector"
    }

    fn store_fingerprint(&self, ctx: &BackendBuildContext) -> String {
        crate::vector_store_inputs(ctx, &self.config_sections())
    }

    fn config_sections(&self) -> Vec<&'static cognee_config_core::SectionSchema> {
        vec![<cognee_vector::PgVectorConfig as cognee_config_core::ConfigSection>::schema()]
    }

    fn supports_collection_dimensions(&self, _ctx: &BackendBuildContext) -> bool {
        true
    }

    async fn build(&self, ctx: &BackendBuildContext) -> Result<Arc<dyn VectorDB>, ComponentError> {
        let url = match ctx.vector_postgres_url.as_ref() {
            Some(Ok(url)) => url,
            Some(Err(cause)) => return Err(ComponentError::Config(cause.clone())),
            None => {
                return Err(ComponentError::Config(
                    "vector_db_provider=pgvector requires a resolved Postgres URL".into(),
                ));
            }
        };
        let tuning = cognee_vector::PgVectorTuning::from_config(&ctx.section());
        let collection_dimensions = collection_dimensions(ctx)?;
        let adapter = cognee_vector::PgVectorAdapter::new(url, ctx.embedding_dimensions)
            .await
            .map_err(|e| ComponentError::VectorDb(format!("pgvector init failed: {e}")))?
            .with_tuning(tuning)
            .with_collection_dimensions(collection_dimensions);
        Ok(Arc::new(adapter))
    }
}

/// Embedded LanceDB backend on non-Android targets.
///
/// Requires the `lancedb` feature. The provider id is target-invariant: on
/// Android (where the LanceDB + Arrow native stack does not cross-compile)
/// `build` transparently falls back to the in-memory brute-force backend.
/// Without the feature this factory is not registered at all, and the same
/// invariance is preserved one layer up by `ANDROID_LANCEDB_FALLBACK` in
/// `ComponentRegistry::resolve_vector_key`.
/// `vector_db_url = ":memory:"` is honored as an explicit brute-force opt-in for
/// ephemeral / test workloads on all targets.
#[cfg(feature = "lancedb")]
pub struct LanceDbFactory;

#[cfg(feature = "lancedb")]
#[async_trait]
impl VectorDbFactory for LanceDbFactory {
    fn provider(&self) -> &str {
        "lancedb"
    }

    /// Only what [`build`](VectorDbFactory::build) reads: the store
    /// directory (`vector.url`, or the system root's
    /// `databases/cognee.lancedb` when that is empty, canonicalized), the
    /// embedding width and `vector.collection_dimensions`. Any other
    /// `vector.*` key, or the system root next to an explicit path, keeps the
    /// engine. `:memory:` (and Android) build brute-force: those keep the
    /// broad inputs, as the brute-force factory does.
    fn store_fingerprint(&self, ctx: &BackendBuildContext) -> String {
        if ctx.vector_db_url == ":memory:" || cfg!(target_os = "android") {
            return crate::vector_store_inputs(ctx, &self.config_sections());
        }
        let path = lancedb_path(ctx);
        let config = ctx.section::<crate::sections::VectorConfig>();
        let dimensions = config.collection_dimensions.raw();
        let width = serde_json::json!(ctx.embedding_dimensions);
        crate::embedded_store_inputs(
            "lancedb",
            &crate::store_location(&path.to_string_lossy()),
            &[
                ("embedding_dimensions", &width),
                ("vector.collection_dimensions", dimensions),
            ],
        )
    }

    /// Only when [`build`](VectorDbFactory::build) really opens LanceDB: not
    /// for `:memory:`, and not on Android, where both are brute-force.
    fn supports_collection_dimensions(&self, ctx: &BackendBuildContext) -> bool {
        ctx.vector_db_url != ":memory:" && cfg!(not(target_os = "android"))
    }

    async fn build(&self, ctx: &BackendBuildContext) -> Result<Arc<dyn VectorDB>, ComponentError> {
        if ctx.vector_db_url == ":memory:" {
            return Ok(Arc::new(BruteForceVectorDB::new()));
        }

        #[cfg(not(target_os = "android"))]
        {
            let path = lancedb_path(ctx);
            let collection_dimensions = collection_dimensions(ctx)?;
            let adapter = cognee_vector::LanceDbAdapter::new(path)
                .await
                .map_err(|e| ComponentError::from_vector_db("lancedb init failed", e))?
                .with_collection_dimensions(collection_dimensions);
            Ok(Arc::new(adapter))
        }
        #[cfg(target_os = "android")]
        {
            tracing::warn!(
                "vector_db_provider='lancedb' is not available on Android; falling back to \
                 in-memory brute-force. Set vector_db_provider='pgvector' for production \
                 durable storage."
            );
            Ok(Arc::new(BruteForceVectorDB::new()))
        }
    }
}

/// The LanceDB store the `lancedb` factory opens for `ctx`: `vector.url`, or
/// `<system root>/databases/cognee.lancedb` when that is empty.
#[cfg(feature = "lancedb")]
pub(crate) fn lancedb_path(ctx: &BackendBuildContext) -> std::path::PathBuf {
    if ctx.vector_db_url.is_empty() {
        ctx.system_root_directory
            .join("databases")
            .join("cognee.lancedb")
    } else {
        std::path::PathBuf::from(&ctx.vector_db_url)
    }
}

/// Pure-Rust in-memory brute-force backend (Android default + `:memory:`
/// escape hatch).
pub struct BruteForceFactory;

#[async_trait]
impl VectorDbFactory for BruteForceFactory {
    fn provider(&self) -> &str {
        "brute-force"
    }

    fn store_fingerprint(&self, ctx: &BackendBuildContext) -> String {
        crate::vector_store_inputs(ctx, &self.config_sections())
    }

    async fn build(&self, _ctx: &BackendBuildContext) -> Result<Arc<dyn VectorDB>, ComponentError> {
        Ok(Arc::new(BruteForceVectorDB::new()))
    }
}

/// In-memory mock backend for tests / Postgres-free local dev.
#[cfg(feature = "testing")]
pub struct MockVectorFactory;

#[cfg(feature = "testing")]
#[async_trait]
impl VectorDbFactory for MockVectorFactory {
    fn provider(&self) -> &str {
        "mock"
    }

    fn store_fingerprint(&self, ctx: &BackendBuildContext) -> String {
        crate::vector_store_inputs(ctx, &self.config_sections())
    }

    async fn build(&self, _ctx: &BackendBuildContext) -> Result<Arc<dyn VectorDB>, ComponentError> {
        Ok(Arc::new(cognee_vector::MockVectorDB::new()))
    }
}
