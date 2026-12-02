//! RDF/OWL ontology file loading using sophia.
//!
//! Mirrors Python's `RDFLibOntologyResolver` loading rules
//! (`cognee/modules/ontology/rdf_xml/RDFLibOntologyResolver.py` and
//! `parse_rdf_content.py`):
//!
//! - **File paths** are parsed once, in the format rdflib's `guess_format`
//!   picks from the extension, or Turtle when it cannot tell. A missing file is
//!   skipped with a warning; a file that exists but does not parse is an error.
//! - **File objects** (readers, [`OntologySource`]s such as stored uploads)
//!   are parsed by trying formats in turn: the format recorded at upload time,
//!   the one the filename suggests, the one the content type names, then
//!   [`RdfFormat::FALLBACK`]. An object no format parses is skipped with a
//!   warning; when none of them parses the load is an error.
//!
//! TriG and N-Quads contribute their default graph only, as parsing them into
//! an rdflib `Graph` does. N3 is read with the Turtle parser: sophia has no N3
//! parser, and N3 without rules or formulae is Turtle.

use sophia_api::dataset::Dataset;
use sophia_api::graph::{Graph, MutableGraph};
use sophia_api::parser::TripleParser;
use sophia_api::prelude::{Iri, Quad, QuadParser, QuadSource};
use sophia_api::source::TripleSource;
use sophia_inmem::dataset::FastDataset;
use sophia_inmem::graph::FastGraph;
use sophia_jsonld::JsonLdParser;
use sophia_turtle::parser::nq;
use sophia_turtle::parser::nt;
use sophia_turtle::parser::trig::TriGParser;
use sophia_turtle::parser::turtle::TurtleParser;
use sophia_xml::parser::RdfXmlParser;
use std::io::Read;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

use crate::error::{OntologyError, OntologyResult};

/// An RDF serialization the loader can parse.
///
/// The names ([`RdfFormat::rdflib_name`]) are rdflib's parser names, the
/// values Python records as an upload's `format`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RdfFormat {
    /// RDF/XML (`xml`): `.owl`, `.rdf`, `.xml`.
    RdfXml,
    /// Turtle (`turtle`): `.ttl`.
    Turtle,
    /// Notation3 (`n3`): `.n3`. Parsed as Turtle.
    N3,
    /// N-Triples (`nt`): `.nt`.
    NTriples,
    /// JSON-LD (`json-ld`): `.jsonld`.
    JsonLd,
    /// TriG (`trig`): `.trig`. Default graph only.
    TriG,
    /// N-Quads (`nquads`): `.nq`. Default graph only.
    NQuads,
}

/// Upload extension (lowercase, without the dot) to format: Python's
/// `EXTENSION_FORMATS`, the one list of accepted upload extensions.
const EXTENSION_FORMATS: &[(&str, RdfFormat)] = &[
    ("owl", RdfFormat::RdfXml),
    ("rdf", RdfFormat::RdfXml),
    ("xml", RdfFormat::RdfXml),
    ("ttl", RdfFormat::Turtle),
    ("n3", RdfFormat::N3),
    ("jsonld", RdfFormat::JsonLd),
    ("nt", RdfFormat::NTriples),
    ("nq", RdfFormat::NQuads),
    ("trig", RdfFormat::TriG),
];

/// Extensions rdflib's `guess_format` knows beyond [`EXTENSION_FORMATS`]
/// (`SUFFIX_FORMAT_MAP`), restricted to formats sophia can parse.
const EXTRA_GUESS_SUFFIXES: &[(&str, RdfFormat)] = &[
    ("json", RdfFormat::JsonLd),
    ("json-ld", RdfFormat::JsonLd),
    ("nquads", RdfFormat::NQuads),
];

/// MIME type to format: Python's `CONTENT_TYPE_FORMATS`.
const CONTENT_TYPE_FORMATS: &[(&str, RdfFormat)] = &[
    ("application/rdf+xml", RdfFormat::RdfXml),
    ("application/xml", RdfFormat::RdfXml),
    ("text/xml", RdfFormat::RdfXml),
    ("text/turtle", RdfFormat::Turtle),
    ("application/x-turtle", RdfFormat::Turtle),
    ("text/n3", RdfFormat::N3),
    ("application/n-triples", RdfFormat::NTriples),
    ("application/n-quads", RdfFormat::NQuads),
    ("application/trig", RdfFormat::TriG),
    ("application/ld+json", RdfFormat::JsonLd),
];

impl RdfFormat {
    /// Python's `FALLBACK_FORMATS`, the order file objects are tried in:
    /// RDF/XML first (uploads are stored as `.owl`), then the rest.
    pub const FALLBACK: [RdfFormat; 7] = [
        RdfFormat::RdfXml,
        RdfFormat::Turtle,
        RdfFormat::N3,
        RdfFormat::NTriples,
        RdfFormat::JsonLd,
        RdfFormat::TriG,
        RdfFormat::NQuads,
    ];

    /// rdflib's parser name for this format (`xml`, `turtle`, `json-ld`, …).
    pub fn rdflib_name(self) -> &'static str {
        match self {
            RdfFormat::RdfXml => "xml",
            RdfFormat::Turtle => "turtle",
            RdfFormat::N3 => "n3",
            RdfFormat::NTriples => "nt",
            RdfFormat::JsonLd => "json-ld",
            RdfFormat::TriG => "trig",
            RdfFormat::NQuads => "nquads",
        }
    }

    /// The format an rdflib parser name selects, for the names Python
    /// records (`xml`, `turtle`, `n3`, `nt`, `json-ld`, `trig`, `nquads`).
    pub fn from_rdflib_name(name: &str) -> Option<Self> {
        Self::FALLBACK
            .into_iter()
            .find(|format| format.rdflib_name() == name)
    }

    /// The format an accepted upload extension names (`owl`, `.ttl`, …;
    /// case-insensitive, with or without the dot). Python's
    /// `EXTENSION_FORMATS`.
    pub fn from_extension(extension: &str) -> Option<Self> {
        let extension = extension.trim_start_matches('.').to_lowercase();
        lookup(EXTENSION_FORMATS, &extension)
    }

    /// The format rdflib's `guess_format` picks from a filename's extension,
    /// or `None` when it cannot tell.
    pub fn guess_from_filename(filename: &str) -> Option<Self> {
        let extension = Path::new(filename)
            .extension()
            .and_then(|ext| ext.to_str())?
            .to_lowercase();
        lookup(EXTENSION_FORMATS, &extension).or_else(|| lookup(EXTRA_GUESS_SUFFIXES, &extension))
    }

    /// The format a MIME type names; parameters (`; charset=utf-8`) and case
    /// are ignored. Python's `CONTENT_TYPE_FORMATS`.
    pub fn from_content_type(content_type: &str) -> Option<Self> {
        let content_type = normalize_content_type(content_type)?;
        lookup(CONTENT_TYPE_FORMATS, &content_type)
    }

    /// The format an upload's filename or content type implies: the
    /// extension wins when it is an accepted one, else the MIME type decides.
    /// Python's `detect_rdf_format`.
    pub fn detect(filename: Option<&str>, content_type: Option<&str>) -> Option<Self> {
        if let Some(format) = filename
            .and_then(|name| Path::new(name).extension())
            .and_then(|ext| ext.to_str())
            .and_then(Self::from_extension)
        {
            return Some(format);
        }
        content_type.and_then(Self::from_content_type)
    }

    /// Accepted upload extensions, with the leading dot, in Python's order
    /// (`supported_rdf_extensions`).
    pub fn supported_extensions() -> Vec<String> {
        EXTENSION_FORMATS
            .iter()
            .map(|(ext, _)| format!(".{ext}"))
            .collect()
    }

    /// Accepted upload MIME types, sorted (`supported_rdf_content_types`).
    pub fn supported_content_types() -> Vec<&'static str> {
        let mut types: Vec<&'static str> = CONTENT_TYPE_FORMATS.iter().map(|(ct, _)| *ct).collect();
        types.sort_unstable();
        types
    }
}

impl std::fmt::Display for RdfFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.rdflib_name())
    }
}

fn lookup(table: &[(&str, RdfFormat)], key: &str) -> Option<RdfFormat> {
    table
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, format)| *format)
}

/// Strip parameters (`; charset=utf-8`) and lowercase a MIME type; `None`
/// when nothing is left. Python's `normalize_content_type`.
pub fn normalize_content_type(content_type: &str) -> Option<String> {
    let normalized = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    (!normalized.is_empty()).then_some(normalized)
}

/// A file object to load: its content plus what is known about its format.
///
/// The counterpart of the file objects Python hands `RDFLibOntologyResolver`
/// (a stored upload carries `rdf_format`, `filename` and `content_type`).
pub struct OntologySource {
    /// The serialized ontology.
    pub reader: Box<dyn Read>,
    /// The original filename, when known.
    pub filename: Option<String>,
    /// The MIME type the content was uploaded with, when known.
    pub content_type: Option<String>,
    /// The format detected when the content was stored, tried first.
    pub format: Option<RdfFormat>,
}

impl OntologySource {
    /// A source with no format information: only [`RdfFormat::FALLBACK`]
    /// is tried.
    pub fn new(reader: Box<dyn Read>) -> Self {
        Self {
            reader,
            filename: None,
            content_type: None,
            format: None,
        }
    }

    /// Set the original filename.
    pub fn with_filename(mut self, filename: impl Into<String>) -> Self {
        self.filename = Some(filename.into());
        self
    }

    /// Set the upload's MIME type.
    pub fn with_content_type(mut self, content_type: impl Into<String>) -> Self {
        self.content_type = Some(content_type.into());
        self
    }

    /// Set the format detected when the content was stored.
    pub fn with_format(mut self, format: RdfFormat) -> Self {
        self.format = Some(format);
        self
    }

    /// The formats to try, in order and without repeats: stored format,
    /// filename guess, content type, then [`RdfFormat::FALLBACK`]. Python's
    /// `_get_candidate_formats`.
    pub fn candidate_formats(&self) -> Vec<RdfFormat> {
        let mut formats = Vec::with_capacity(RdfFormat::FALLBACK.len() + 3);
        formats.extend(self.format);
        formats.extend(
            self.filename
                .as_deref()
                .and_then(RdfFormat::guess_from_filename),
        );
        formats.extend(
            self.content_type
                .as_deref()
                .and_then(RdfFormat::from_content_type),
        );
        formats.extend(RdfFormat::FALLBACK);
        let mut seen = std::collections::HashSet::with_capacity(formats.len());
        formats.retain(|format| seen.insert(*format));
        formats
    }

    fn display_name(&self) -> &str {
        self.filename.as_deref().unwrap_or("<reader>")
    }
}

/// Input sources for ontology files.
pub enum OntologyFileInput {
    /// Single file path
    Path(PathBuf),
    /// Multiple file paths
    Paths(Vec<PathBuf>),
    /// Single reader with no format information (e.g., in-memory buffer)
    Reader(Box<dyn Read>),
    /// Multiple readers with no format information
    Readers(Vec<Box<dyn Read>>),
    /// File objects carrying their filename, content type or stored format
    Sources(Vec<OntologySource>),
}

impl From<PathBuf> for OntologyFileInput {
    fn from(path: PathBuf) -> Self {
        OntologyFileInput::Path(path)
    }
}

impl From<Vec<PathBuf>> for OntologyFileInput {
    fn from(paths: Vec<PathBuf>) -> Self {
        OntologyFileInput::Paths(paths)
    }
}

impl<'a> From<&'a str> for OntologyFileInput {
    fn from(path: &'a str) -> Self {
        OntologyFileInput::Path(PathBuf::from(path))
    }
}

impl From<Vec<&str>> for OntologyFileInput {
    fn from(paths: Vec<&str>) -> Self {
        OntologyFileInput::Paths(paths.into_iter().map(PathBuf::from).collect())
    }
}

impl From<Vec<OntologySource>> for OntologyFileInput {
    fn from(sources: Vec<OntologySource>) -> Self {
        OntologyFileInput::Sources(sources)
    }
}

/// Load ontology files and merge them into a single graph.
///
/// Returns `Ok(None)` when nothing was given or every path was missing.
///
/// # Errors
///
/// - [`OntologyError::ParseError`] when a file path exists but does not
///   parse, or when file objects were given and none of them parses.
/// - [`OntologyError::FileNotFound`] when an existing path cannot be read.
pub fn load_ontology_files(input: OntologyFileInput) -> OntologyResult<Option<FastGraph>> {
    match input {
        OntologyFileInput::Path(path) => load_paths(std::slice::from_ref(&path)),
        OntologyFileInput::Paths(paths) => load_paths(&paths),
        OntologyFileInput::Reader(reader) => load_sources(vec![OntologySource::new(reader)]),
        OntologyFileInput::Readers(readers) => {
            load_sources(readers.into_iter().map(OntologySource::new).collect())
        }
        OntologyFileInput::Sources(sources) => load_sources(sources),
    }
}

fn load_paths(paths: &[PathBuf]) -> OntologyResult<Option<FastGraph>> {
    if paths.is_empty() {
        info!("No ontology file provided. No owl ontology will be attached to the graph.");
        return Ok(None);
    }

    let mut merged_graph = FastGraph::new();
    let mut loaded_count = 0;

    for path in paths {
        if !path.exists() {
            warn!(
                "Ontology file '{}' not found. Skipping this file.",
                path.display()
            );
            continue;
        }
        let graph = load_path(path)?;
        merge_into(&mut merged_graph, &graph, &path.display().to_string())?;
        info!("Ontology loaded successfully from file: {}", path.display());
        loaded_count += 1;
    }

    if loaded_count == 0 {
        info!("No valid ontology files found. No owl ontology will be attached to the graph.");
        Ok(None)
    } else {
        info!("Total ontology files loaded: {}", loaded_count);
        Ok(Some(merged_graph))
    }
}

/// Parse one existing file in the format its extension implies, or Turtle.
fn load_path(path: &Path) -> OntologyResult<FastGraph> {
    let bytes = std::fs::read(path).map_err(|e| {
        OntologyError::FileNotFound(format!("Failed to read file '{}': {}", path.display(), e))
    })?;
    let content = String::from_utf8(bytes).map_err(|e| {
        OntologyError::ParseError(format!(
            "Ontology file '{}' is not valid UTF-8: {e}",
            path.display()
        ))
    })?;

    let guessed = path.to_str().and_then(RdfFormat::guess_from_filename);
    let format = guessed.unwrap_or(RdfFormat::Turtle);

    // rdflib parses a local file with the file's location as base IRI.
    let parsed = parse_rdf(&content, format, path_base_iri(path).as_ref());

    parsed.map_err(|e| {
        let reason = if guessed.is_none() {
            format!(
                "Could not guess RDF format for '{}' from its extension, so tried Turtle but failed: {e}",
                path.display()
            )
        } else {
            format!("Failed to parse ontology file '{}': {e}", path.display())
        };
        OntologyError::ParseError(reason)
    })
}

fn load_sources(sources: Vec<OntologySource>) -> OntologyResult<Option<FastGraph>> {
    if sources.is_empty() {
        info!("No ontology file provided. No owl ontology will be attached to the graph.");
        return Ok(None);
    }

    let mut merged_graph = FastGraph::new();
    let mut loaded_count = 0;

    for source in sources {
        let name = source.display_name().to_string();
        match load_source(source) {
            Ok((graph, format)) => {
                merge_into(&mut merged_graph, &graph, &name)?;
                info!("Ontology loaded successfully from file object '{name}' as {format}");
                loaded_count += 1;
            }
            Err(e) => warn!("Failed to parse ontology file object '{name}': {e}"),
        }
    }

    if loaded_count == 0 {
        return Err(OntologyError::ParseError(
            "No valid ontology file objects could be parsed. \
             No owl ontology will be attached to the graph."
                .to_string(),
        ));
    }
    info!("Total ontology file objects loaded: {}", loaded_count);
    Ok(Some(merged_graph))
}

/// Parse one file object with the first candidate format that accepts it.
/// Python's `parse_rdf_content`.
fn load_source(mut source: OntologySource) -> OntologyResult<(FastGraph, RdfFormat)> {
    let candidates = source.candidate_formats();
    let mut bytes = Vec::new();
    source
        .reader
        .read_to_end(&mut bytes)
        .map_err(|e| OntologyError::FileNotFound(format!("Failed to read from reader: {e}")))?;
    let content = String::from_utf8(bytes)
        .map_err(|e| OntologyError::ParseError(format!("content is not valid UTF-8: {e}")))?;

    let base = source_base_iri(source.filename.as_deref());
    let mut errors = Vec::with_capacity(candidates.len());
    for format in candidates {
        match parse_rdf(&content, format, base.as_ref()) {
            Ok(graph) => return Ok((graph, format)),
            Err(e) => {
                debug!("RDF content is not {format}, trying next format: {e}");
                errors.push(format!("{format}: {e}"));
            }
        }
    }
    Err(OntologyError::ParseError(format!(
        "Tried formats: {}",
        errors.join("; ")
    )))
}

fn merge_into(target: &mut FastGraph, graph: &FastGraph, name: &str) -> OntologyResult<()> {
    target.insert_all(graph.triples()).map_err(|e| {
        OntologyError::ParseError(format!("Failed to merge graph from '{name}': {e}"))
    })?;
    Ok(())
}

/// The base IRI for a local file: its canonical location as a `file:` URL,
/// percent-encoded so spaces, `#` or `%` in the path keep it a valid IRI.
fn path_base_iri(path: &Path) -> Option<Iri<String>> {
    let absolute = path.canonicalize().ok()?;
    let url = url::Url::from_file_path(absolute).ok()?;
    Iri::new(url.to_string()).ok()
}

/// The base IRI for a file object: `file:///<filename>` (or
/// `file:///ontology`), so relative IRIs such as `rdf:about="#Car"` or
/// `<#Car>` resolve, as rdflib resolves them against a default base. Their
/// local names — what grounding matches on — are the same either way.
fn source_base_iri(filename: Option<&str>) -> Option<Iri<String>> {
    let mut url = url::Url::parse("file:///").ok()?;
    url.path_segments_mut().ok()?.pop_if_empty().push(
        filename
            .filter(|name| !name.is_empty())
            .unwrap_or("ontology"),
    );
    Iri::new(url.to_string()).ok()
}

/// Parse RDF content in one format, resolving relative IRIs against `base`
/// (N-Triples and N-Quads have none; JSON-LD keeps its own `@base`). Quad
/// formats keep their default graph.
fn parse_rdf(
    content: &str,
    format: RdfFormat,
    base: Option<&Iri<String>>,
) -> OntologyResult<FastGraph> {
    let parse_error =
        |e: &dyn std::fmt::Display| OntologyError::ParseError(format!("{format} parse error: {e}"));
    match format {
        RdfFormat::Turtle | RdfFormat::N3 => TurtleParser {
            base: base.cloned(),
        }
        .parse_str(content)
        .collect_triples()
        .map_err(|e| parse_error(&e)),
        RdfFormat::NTriples => nt::parse_str(content)
            .collect_triples()
            .map_err(|e| parse_error(&e)),
        RdfFormat::RdfXml => RdfXmlParser {
            base: base.cloned(),
        }
        .parse_str(content)
        .collect_triples()
        .map_err(|e| parse_error(&e)),
        RdfFormat::JsonLd => parse_jsonld(content).map_err(|e| parse_error(&e)),
        RdfFormat::TriG => {
            let dataset: FastDataset = TriGParser {
                base: base.cloned(),
            }
            .parse_str(content)
            .collect_quads()
            .map_err(|e| parse_error(&e))?;
            default_graph(&dataset).map_err(|e| parse_error(&e))
        }
        RdfFormat::NQuads => {
            let dataset: FastDataset = nq::parse_str(content)
                .collect_quads()
                .map_err(|e| parse_error(&e))?;
            default_graph(&dataset).map_err(|e| parse_error(&e))
        }
    }
}

/// Parse JSON-LD, keeping the default graph.
///
/// Content that is not JSON is refused before the JSON-LD parser sees it, as
/// Python's `refuse_remote_jsonld_contexts` does. The parser itself runs on a
/// scoped thread: sophia's `JsonLdParser::parse_str` builds a tokio runtime
/// and blocks on it, which panics on a thread already driving one (any async
/// caller, such as an HTTP handler). Remote `@context` documents are never
/// fetched (the parser's default `NoLoader`).
fn parse_jsonld(content: &str) -> Result<FastGraph, Box<dyn std::error::Error + Send + Sync>> {
    serde_json::from_str::<serde::de::IgnoredAny>(content)?;
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                JsonLdParser::new()
                    .parse_str(content)
                    .filter_quads(|q| q.g().is_none())
                    .map_quads(Quad::into_triple)
                    .collect_triples::<FastGraph>()
                    .map_err(|e| e.to_string().into())
            })
            .join()
            .unwrap_or_else(|_| Err("the JSON-LD parser panicked".into()))
    })
}

/// The default-graph triples of a parsed dataset; named graphs are dropped.
fn default_graph(dataset: &FastDataset) -> Result<FastGraph, Box<dyn std::error::Error>> {
    let mut graph = FastGraph::new();
    for quad in dataset.quads() {
        let quad = quad?;
        if quad.g().is_none() {
            let [s, p, o] = quad.spog().0;
            graph.insert(s, p, o)?;
        }
    }
    Ok(graph)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const TURTLE: &str = "@prefix ex: <http://example.org#> .\nex:Car a ex:Vehicle .\n";
    const RDFXML: &str = r#"<?xml version="1.0"?>
        <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
                 xmlns:ex="http://example.org#">
          <rdf:Description rdf:about="http://example.org#Car">
            <rdf:type rdf:resource="http://example.org#Vehicle"/>
          </rdf:Description>
        </rdf:RDF>"#;
    const JSONLD: &str = r#"{
        "@context": {
            "rdf": "http://www.w3.org/1999/02/22-rdf-syntax-ns#",
            "ex": "http://example.org#",
            "type": {"@id": "rdf:type", "@type": "@id"}
        },
        "@id": "ex:Car",
        "type": "ex:Vehicle"
    }"#;
    const NTRIPLES: &str = "<http://example.org#Car> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org#Vehicle> .\n";
    const TRIG: &str = "@prefix ex: <http://example.org#> .\nex:Car a ex:Vehicle .\nex:g { ex:Bike a ex:Vehicle . }\n";
    const NQUADS: &str = "<http://example.org#Car> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org#Vehicle> .\n<http://example.org#Bike> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org#Vehicle> <http://example.org#g> .\n";

    fn triple_count(graph: &FastGraph) -> usize {
        graph.triples().count()
    }

    fn source(content: &str) -> OntologySource {
        OntologySource::new(Box::new(Cursor::new(content.as_bytes().to_vec())))
    }

    fn write(dir: &tempfile::TempDir, name: &str, content: &str) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn format_names_round_trip_rdflib_names() {
        for format in RdfFormat::FALLBACK {
            assert_eq!(
                RdfFormat::from_rdflib_name(format.rdflib_name()),
                Some(format)
            );
        }
        assert_eq!(RdfFormat::from_rdflib_name("rdfa"), None);
    }

    #[test]
    fn extension_table_matches_python() {
        assert_eq!(
            RdfFormat::supported_extensions(),
            [
                ".owl", ".rdf", ".xml", ".ttl", ".n3", ".jsonld", ".nt", ".nq", ".trig"
            ]
        );
        assert_eq!(RdfFormat::from_extension(".OWL"), Some(RdfFormat::RdfXml));
        assert_eq!(RdfFormat::from_extension("trig"), Some(RdfFormat::TriG));
        // `.json` is a guess_format suffix, not an accepted upload extension.
        assert_eq!(RdfFormat::from_extension("json"), None);
        assert_eq!(RdfFormat::from_extension("txt"), None);
    }

    #[test]
    fn guess_matches_rdflib_guess_format() {
        let cases = [
            ("a.owl", Some(RdfFormat::RdfXml)),
            ("a.OWL", Some(RdfFormat::RdfXml)),
            ("a.xml", Some(RdfFormat::RdfXml)),
            ("a.rdf", Some(RdfFormat::RdfXml)),
            ("a.ttl", Some(RdfFormat::Turtle)),
            ("a.n3", Some(RdfFormat::N3)),
            ("a.nt", Some(RdfFormat::NTriples)),
            ("a.nq", Some(RdfFormat::NQuads)),
            ("a.trig", Some(RdfFormat::TriG)),
            ("a.jsonld", Some(RdfFormat::JsonLd)),
            ("a.json", Some(RdfFormat::JsonLd)),
            ("a.txt", None),
            ("a", None),
        ];
        for (name, expected) in cases {
            assert_eq!(RdfFormat::guess_from_filename(name), expected, "{name}");
        }
    }

    #[test]
    fn content_types_match_python() {
        assert_eq!(
            RdfFormat::from_content_type("Text/Turtle; charset=utf-8"),
            Some(RdfFormat::Turtle)
        );
        assert_eq!(
            RdfFormat::from_content_type("application/n-quads"),
            Some(RdfFormat::NQuads)
        );
        assert_eq!(
            RdfFormat::from_content_type("application/octet-stream"),
            None
        );
        assert_eq!(RdfFormat::supported_content_types().len(), 10);
        assert_eq!(normalize_content_type("  ; x=y"), None);
    }

    #[test]
    fn detect_prefers_known_extension_then_mime() {
        assert_eq!(
            RdfFormat::detect(Some("onto.owl"), Some("text/turtle")),
            Some(RdfFormat::RdfXml)
        );
        assert_eq!(
            RdfFormat::detect(Some("onto.data"), Some("text/turtle")),
            Some(RdfFormat::Turtle)
        );
        assert_eq!(RdfFormat::detect(Some("onto.data"), None), None);
        assert_eq!(
            RdfFormat::detect(None, Some("application/ld+json")),
            Some(RdfFormat::JsonLd)
        );
    }

    #[test]
    fn candidate_order_is_stored_then_filename_then_mime_then_fallback() {
        let candidates = source("")
            .with_format(RdfFormat::NQuads)
            .with_filename("upload.jsonld")
            .with_content_type("text/n3")
            .candidate_formats();
        assert_eq!(
            candidates,
            [
                RdfFormat::NQuads,
                RdfFormat::JsonLd,
                RdfFormat::N3,
                RdfFormat::RdfXml,
                RdfFormat::Turtle,
                RdfFormat::NTriples,
                RdfFormat::TriG,
            ]
        );
        assert_eq!(source("").candidate_formats(), RdfFormat::FALLBACK);
    }

    #[test]
    fn every_format_parses() {
        let cases = [
            (TURTLE, RdfFormat::Turtle, 1),
            (TURTLE, RdfFormat::N3, 1),
            (RDFXML, RdfFormat::RdfXml, 1),
            (JSONLD, RdfFormat::JsonLd, 1),
            (NTRIPLES, RdfFormat::NTriples, 1),
            // Named graphs are dropped, as rdflib's `Graph().parse` does.
            (TRIG, RdfFormat::TriG, 1),
            (NQUADS, RdfFormat::NQuads, 1),
        ];
        for (content, format, expected) in cases {
            let graph =
                parse_rdf(content, format, None).unwrap_or_else(|e| panic!("{format}: {e}"));
            assert_eq!(triple_count(&graph), expected, "{format}");
        }
    }

    #[test]
    fn ntriples_parser_rejects_turtle() {
        assert!(parse_rdf(TURTLE, RdfFormat::NTriples, None).is_err());
        assert!(parse_rdf(TURTLE, RdfFormat::NQuads, None).is_err());
    }

    #[test]
    fn invalid_content_is_rejected() {
        assert!(parse_rdf("invalid turtle syntax !!!", RdfFormat::Turtle, None).is_err());
        assert!(
            parse_rdf(
                "<rdf:RDF><rdf:Description></rdf:RDF>",
                RdfFormat::RdfXml,
                None
            )
            .is_err()
        );
        assert!(parse_rdf("{invalid json-ld}", RdfFormat::JsonLd, None).is_err());
    }

    #[test]
    fn empty_turtle_is_an_empty_graph() {
        assert_eq!(
            triple_count(&parse_rdf("", RdfFormat::Turtle, None).unwrap()),
            0
        );
    }

    #[tokio::test]
    async fn jsonld_parses_inside_an_async_runtime() {
        // sophia's JSON-LD parser starts its own runtime; called directly from
        // here it would panic ("Cannot start a runtime from within a runtime").
        let graph = parse_rdf(JSONLD, RdfFormat::JsonLd, None).expect("JSON-LD parses");
        assert_eq!(triple_count(&graph), 1);
        let err = load_ontology_files(OntologyFileInput::Reader(Box::new(Cursor::new(
            b"not rdf at all {".to_vec(),
        ))))
        .expect_err("nothing parses, and nothing panics");
        assert!(
            err.to_string().contains("No valid ontology file objects"),
            "{err}"
        );
    }

    #[test]
    fn remote_jsonld_context_is_not_fetched() {
        let remote = r#"{"@context": "http://127.0.0.1:9/context.jsonld", "@id": "http://example.org#Car", "@type": "http://example.org#Vehicle"}"#;
        assert!(parse_rdf(remote, RdfFormat::JsonLd, None).is_err());
        let err = load_source(source(remote).with_format(RdfFormat::JsonLd))
            .expect_err("no format reads JSON-LD with a remote context");
        assert!(err.to_string().contains("json-ld"), "{err}");
    }

    #[test]
    fn mislabelled_source_parses_via_fallback() {
        // Turtle stored as `.owl` (how Python stores every upload).
        let (graph, format) =
            load_source(source(TURTLE).with_filename("stored.owl")).expect("fallback to turtle");
        assert_eq!(format, RdfFormat::Turtle);
        assert_eq!(triple_count(&graph), 1);

        let (_, format) = load_source(source(NQUADS)).expect("fallback to n-quads");
        assert_eq!(format, RdfFormat::NQuads);
    }

    #[test]
    fn stored_format_is_tried_first() {
        // N-Triples is valid Turtle too; the stored format decides.
        let (_, format) = load_source(source(NTRIPLES).with_format(RdfFormat::NTriples)).unwrap();
        assert_eq!(format, RdfFormat::NTriples);
        let (_, format) = load_source(source(NTRIPLES)).unwrap();
        assert_eq!(format, RdfFormat::Turtle);
    }

    #[test]
    fn sources_skip_unparsable_objects_but_fail_when_none_parse() {
        let graph = load_ontology_files(OntologyFileInput::Sources(vec![
            source("not rdf at all {"),
            source(TURTLE),
        ]))
        .unwrap()
        .expect("one source parsed");
        assert_eq!(triple_count(&graph), 1);

        let err = load_ontology_files(OntologyFileInput::Reader(Box::new(Cursor::new(
            b"not rdf at all {".to_vec(),
        ))))
        .expect_err("no source parsed");
        assert!(
            err.to_string().contains("No valid ontology file objects"),
            "{err}"
        );

        assert!(
            load_ontology_files(OntologyFileInput::Readers(vec![]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn missing_path_is_skipped() {
        assert!(
            load_ontology_files(OntologyFileInput::from("nonexistent.ttl"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn path_formats_follow_the_extension() {
        let dir = tempfile::tempdir().unwrap();
        let paths = vec![
            write(&dir, "a.ttl", TURTLE),
            write(&dir, "b.owl", RDFXML),
            write(&dir, "c.trig", TRIG),
            write(&dir, "d.nq", NQUADS),
            write(&dir, "e.n3", TURTLE),
            write(&dir, "f.json", JSONLD),
        ];
        let graph = load_ontology_files(OntologyFileInput::Paths(paths))
            .unwrap()
            .expect("all paths load");
        // Car a Vehicle, merged from every file.
        assert_eq!(triple_count(&graph), 1);
    }

    #[test]
    fn unknown_extension_is_read_as_turtle() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(&dir, "onto.txt", TURTLE);
        let graph = load_ontology_files(OntologyFileInput::Path(path))
            .unwrap()
            .expect("turtle default");
        assert_eq!(triple_count(&graph), 1);

        let path = write(&dir, "onto.data", RDFXML);
        let err = load_ontology_files(OntologyFileInput::Path(path)).expect_err("not turtle");
        assert!(err.to_string().contains("tried Turtle"), "{err}");
    }

    #[test]
    fn existing_path_that_fails_to_parse_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // A path is parsed once, in its extension's format: no fallback.
        let mislabelled = write(&dir, "turtle.owl", TURTLE);
        let present = write(&dir, "ok.ttl", TURTLE);
        let err = load_ontology_files(OntologyFileInput::Paths(vec![present, mislabelled]))
            .expect_err("a broken file fails the load");
        assert!(err.to_string().contains("turtle.owl"), "{err}");
    }

    #[test]
    fn paths_with_spaces_hashes_and_percents_load() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("My Ontologies #1 100%");
        std::fs::create_dir(&sub).unwrap();
        for name in ["rel onto.ttl", "rel.n3", "no-extension"] {
            let path = sub.join(name);
            std::fs::write(&path, "<#Car> a <#Vehicle> .\n").unwrap();
            let graph = load_ontology_files(OntologyFileInput::Path(path))
                .unwrap_or_else(|e| panic!("{name}: {e}"))
                .expect("loaded");
            assert_eq!(triple_count(&graph), 1, "{name}");
        }
    }

    #[test]
    fn sources_resolve_relative_iris() {
        // Protégé-style RDF/XML without xml:base, and Turtle with `<#Car>`:
        // rdflib loads both from a file object.
        let rdfxml = r##"<?xml version="1.0"?>
            <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
                     xmlns:owl="http://www.w3.org/2002/07/owl#">
              <owl:Class rdf:about="#Car"/>
            </rdf:RDF>"##;
        for (content, name) in [
            (rdfxml, Some("onto.owl")),
            (
                "<#Car> a <http://www.w3.org/2002/07/owl#Class> .",
                Some("my onto #2.ttl"),
            ),
            ("<#Car> a <http://www.w3.org/2002/07/owl#Class> .", None),
        ] {
            let mut src = source(content);
            if let Some(name) = name {
                src = src.with_filename(name);
            }
            let (graph, _) = load_source(src).unwrap_or_else(|e| panic!("{name:?}: {e}"));
            assert_eq!(triple_count(&graph), 1, "{name:?}");
        }
        assert_eq!(
            source_base_iri(Some("my onto #2.ttl")).unwrap().as_str(),
            "file:///my%20onto%20%232.ttl"
        );
    }

    #[test]
    fn relative_iris_in_a_turtle_path_resolve_against_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(&dir, "rel.ttl", "<#Car> a <#Vehicle> .\n");
        let graph = load_ontology_files(OntologyFileInput::Path(path))
            .unwrap()
            .expect("relative IRIs resolve");
        assert_eq!(triple_count(&graph), 1);
    }
}
