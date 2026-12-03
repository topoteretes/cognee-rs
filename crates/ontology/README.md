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
