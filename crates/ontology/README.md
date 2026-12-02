# cognee-ontology

RDF/OWL ontology integration for the cognee knowledge-graph pipeline — fuzzy entity matching, subgraph extraction, and multi-format parsing (RDF/XML, Turtle, N3, N-Triples, JSON-LD, TriG, N-Quads).

## Formats

The loader follows Python's `RDFLibOntologyResolver`:

- **A file path** is parsed once, in the format its extension implies (rdflib's
  `guess_format`: `.owl`/`.rdf`/`.xml`, `.ttl`, `.n3`, `.nt`, `.nq`, `.trig`,
  `.jsonld`/`.json`). An unknown extension is read as Turtle. A missing file is
  skipped with a warning; a file that exists but does not parse fails the load.
- **A file object** (`OntologyFileInput::Reader`/`Readers`, or an
  `OntologySource` carrying a stored format, filename and content type) tries
  formats in turn: stored format, filename guess, content type, then
  `RdfFormat::FALLBACK` (`xml`, `turtle`, `n3`, `nt`, `json-ld`, `trig`,
  `nquads`). One that no format parses is skipped; if none parses, the load fails.

TriG and N-Quads contribute their default graph only. N3 is read with the Turtle
parser, which covers N3 without rules or formulae. JSON-LD documents whose
`@context` names a remote document are not fetched, so they fail to parse.
`RdfFormat::detect`, `supported_extensions` and `supported_content_types` are the
upload rules (Python's `detect_rdf_format`).

## Differences from rdflib

Some files rdflib reads do not load here:

- **N3 that uses rules or formulae** (`=`, `=>`, `{ … }`): N3 is read with the
  Turtle parser.
- **RDF/XML that is not UTF-8**, e.g. `encoding="ISO-8859-1"`.
- **TriX given by path** (`.trix`): there is no TriX parser, so it is read as
  Turtle and fails.
- **XML that is not RDF/XML**, e.g. Protégé's OWL/XML
  (`<Ontology xmlns="http://www.w3.org/2002/07/owl#"><Declaration><Class IRI="#Car"/>…`):
  rdflib reads it as RDF/XML anyway, and one holding only declarations loads as
  blank-node classes, not as the classes it declares. The RDF/XML parser here
  rejects it.

A file that does not parse is an error, so a configured ontology in one of these
forms fails the run (and the startup of a server that builds its ontology at
startup). An uploaded `.n3` with rules or OWL/XML `.owl` uploads fine, since
`upload` checks only the extension or content type, and then fails the cognify
that names its key (`Failed to load ontology: …`).

## Stored uploads

`OntologyManager` keeps per-user uploads in Python's `OntologyService` layout, so
a data root either SDK wrote can be read by the other:

```text
<root>/<user_id>/
  metadata.json                        # { "<key>": {filename, content_type, format, size_bytes, uploaded_at, description} }
  <blake2s-128 hex of the key>.owl     # whatever the upload's syntax
```

- Keys follow Python's rule `^[A-Za-z0-9][A-Za-z0-9_.-]{0,127}$`, after trimming,
  on upload, read and delete (`validate_ontology_key`).
- An upload's format comes from its extension, else its content type
  (`RdfFormat::detect`); anything else is `OntologyError::UnsupportedFormat`,
  whose text is Python's (`unsupported_ontology_format_message`). The format is
  recorded in the index.
- `get_files` returns each stored ontology with its filename, content type and
  format; `StoredOntology::into_source` hands it to the loader so the recorded
  format is tried first.
- Index entries are keyed by ontology key, `uploaded_at` is written as Python's
  `isoformat()`, and fields this version does not know are kept on rewrite.

Pass the data root as `root` to share uploads with a Python server on the same
root. Storage is local files; object stores are SDK-1886.

## Enumerating an ontology's terms

`OntologyResolver::terms()` returns the ontology's `owl:Class` and
`owl:ObjectProperty` subjects as an `OntologyTerms`: two URI-sorted, URI-deduplicated
pools of `OntologyTerm { uri, label, comment }` carrying the **raw** `rdfs:label` and
`rdfs:comment` lexical forms, with `None` meaning "predicate absent".

It is the raw material for deriving a closed-set extraction schema (a fixed list of
entity and relation types) from an ontology, which `build_lookup` cannot supply —
that collects classes and individuals only, and never properties. Normalisation is
deliberately left to the caller, because callers normalise differently.

`terms()` is a **default** method returning an empty `OntologyTerms`, so existing
implementors keep compiling; `RdfLibOntologyResolver` overrides it by walking its
graph.

Part of [cognee-rs](https://github.com/topoteretes/cognee-rs) — see the [project README](../../README.md) for an architecture overview and how the pieces fit together.

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
