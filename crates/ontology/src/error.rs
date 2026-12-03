//! Error types for ontology operations.

use thiserror::Error;

/// Errors that can occur during ontology operations.
#[derive(Error, Debug)]
pub enum OntologyError {
    /// Ontology file not found at the specified path.
    #[error("Ontology file not found: {0}")]
    FileNotFound(String),

    /// Error parsing ontology file (RDF/OWL).
    #[error("Ontology parsing error: {0}")]
    ParseError(String),

    /// Error matching entities against ontology.
    #[error("Entity matching error: {0}")]
    MatchingError(String),

    /// Invalid ontology file format (unsupported extension).
    #[error("Invalid ontology file format: {0}")]
    InvalidFormat(String),

    /// Ontology not found (key does not exist in metadata).
    #[error("Ontology not found: {0}")]
    NotFound(String),

    /// Duplicate ontology key (already exists for user).
    #[error("Duplicate ontology key: {0}")]
    DuplicateKey(String),

    /// An ontology key (or upload filename) that the key rule rejects.
    #[error("{0}")]
    InvalidKey(String),

    /// An upload whose filename and content type name no supported RDF format.
    #[error("{0}")]
    UnsupportedFormat(String),

    /// Strict mode over an ontology with no classes or individuals
    /// (Python's `EmptyOntologyInStrictModeError`).
    #[error("{0}")]
    EmptyInStrictMode(String),

    /// I/O error during ontology file operations.
    #[error("IO error: {0}")]
    Io(String),
}

/// Result type for ontology operations.
pub type OntologyResult<T> = Result<T, OntologyError>;
