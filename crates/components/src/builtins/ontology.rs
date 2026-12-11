//! Built-in ontology resolver factory: RDF (via the rdflib-compatible loader).

use std::sync::Arc;

use async_trait::async_trait;
use cognee_ontology::{
    FuzzyMatchingStrategy, OntologyFileInput, OntologyResolver, RdfLibOntologyResolver,
};

use crate::context::BackendBuildContext;
use crate::error::ComponentError;
use crate::sections::OntologyConfig;
use crate::traits::OntologyResolverFactory;

/// Loads OWL/Turtle/RDF ontology files (Python's `RDFLibOntologyResolver`).
pub struct RdfLibOntologyFactory;

#[async_trait]
impl OntologyResolverFactory for RdfLibOntologyFactory {
    fn provider(&self) -> &str {
        "rdflib"
    }

    async fn build(
        &self,
        ctx: &BackendBuildContext,
        file_path: &str,
    ) -> Result<Arc<dyn OntologyResolver>, ComponentError> {
        let strategy = ctx.section::<OntologyConfig>().matching_strategy;
        if !strategy.trim().eq_ignore_ascii_case("fuzzy") {
            tracing::warn!(
                strategy,
                "ontology.matching_strategy: only `fuzzy` is implemented; using it"
            );
        }
        let resolver = RdfLibOntologyResolver::with_strategy(
            ontology_file_input(file_path),
            Box::new(FuzzyMatchingStrategy::default()),
        )
        .map_err(|e| ComponentError::Ontology(format!("initialization failed: {e}")))?;
        Ok(Arc::new(resolver))
    }
}

/// The files `ontology.file_path` names: one path, or several separated by
/// commas, each trimmed. Python's `get_ontology_resolver_from_env`.
pub fn ontology_file_input(file_path: &str) -> OntologyFileInput {
    if file_path.contains(',') {
        OntologyFileInput::Paths(ontology_file_paths(file_path))
    } else {
        OntologyFileInput::Path(file_path.into())
    }
}

/// The comma-separated entries of an ontology file path list, trimmed.
/// An empty entry stays, and is skipped at load as a missing file.
pub fn ontology_file_paths(file_path: &str) -> Vec<std::path::PathBuf> {
    file_path
        .split(',')
        .map(|path| path.trim().into())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn a_single_path_is_kept_whole() {
        assert!(matches!(
            ontology_file_input("dir/onto.owl"),
            OntologyFileInput::Path(p) if p.as_path() == std::path::Path::new("dir/onto.owl")
        ));
    }

    #[test]
    fn comma_separated_paths_are_split_and_trimmed() {
        assert_eq!(
            ontology_file_paths(" a.ttl , b.owl,c.nt,"),
            [
                PathBuf::from("a.ttl"),
                PathBuf::from("b.owl"),
                PathBuf::from("c.nt"),
                PathBuf::new(),
            ]
        );
        assert!(matches!(
            ontology_file_input("a.ttl,b.owl"),
            OntologyFileInput::Paths(p) if p.len() == 2
        ));
    }
}
