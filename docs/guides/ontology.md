# Grounding Extraction with an Ontology

## What it does

Supplies an ontology (any RDF serialization rdflib reads that this SDK can
parse: RDF/XML and OWL, Turtle, N3, N-Triples, JSON-LD, TriG, N-Quads; see
[Supported formats](#supported-formats)) to cognify so extracted entities are
matched and grounded against a known vocabulary. The
[`OntologyResolver`](../../crates/ontology/src/) loads the files and matches
extracted entity names/types to ontology terms during knowledge-graph
extraction.

## When to use it

- You have a controlled vocabulary / taxonomy and want extraction to align with
  it (consistent entity types, canonical names).
- You want to constrain or normalize the messy free-form output of an LLM
  (strict mode drops what the ontology does not ground).

## CLI

`cognee-cli cognify` exposes the ontology file directly:

```bash
cognee-cli cognify -d my_dataset --ontology-file ./ontologies/domain.owl
cognee-cli cognify -d my_dataset --ontology-file ./core.ttl,./extra.owl --ontology-mode strict
```

- `--ontology-file <path[,path…]>` (`cognify`, `add-and-cognify`, `update`)
  overrides `ontology.file_path` for one run. It takes a comma-separated list;
  each entry is trimmed and every file is loaded into one ontology. The CLI
  refuses to start when a listed file is missing (`Ontology file not found: …`,
  exit code 1).
- `--ontology-mode annotate|strict` (`cognify`, `add-and-cognify`, `update`,
  `remember`) overrides `ontology.mode` for one run. Python's CLI has no such
  flag; it is the per-call `ontology_config["ontology_mode"]` of Python's
  `cognify()`.
- `cognee-cli remember` grounds in the configured ontology
  (`ontology.file_path`), as Python's `remember()` does.

See [`crates/cli/src/cli.rs`](../../crates/cli/src/cli.rs) (`CognifyArgs`,
`OntologyModeArgs`).

## Configuration (env / config keys)

You can also set the ontology globally instead of per-invocation:

| Env var | Config key (alias) | Default |
|---|---|---|
| `ONTOLOGY_FILE_PATH` | `ontology.file_path` (`ontology_file_path`) | _(empty)_ |
| `ONTOLOGY_RESOLVER` | `ontology.resolver` (`ontology_resolver`) | `rdflib` |
| `ONTOLOGY_MATCHING_STRATEGY` | `ontology.matching_strategy` (`ontology_matching_strategy`) | `fuzzy` |
| `ONTOLOGY_MODE` | `ontology.mode` (`ontology_mode`) | `annotate` |

```bash
export ONTOLOGY_FILE_PATH=./ontologies/core.ttl,./ontologies/extra.owl
export ONTOLOGY_MODE=strict
cognee-cli cognify -d my_dataset
```

`ontology.file_path` may name several files separated by commas, as in Python;
each entry is trimmed and all of them are loaded into one ontology. The resolver
skips a missing file with a warning, so a missing file in `ONTOLOGY_FILE_PATH` is
skipped, not refused; only `--ontology-file` is checked up front (see above). In
strict mode an ontology left empty that way is refused (see below).

`ontology.resolver` selects an `OntologyResolverFactory` on the component
registry. Only `rdflib` is built in, and it implements only the `fuzzy` matching
strategy (it warns on any other). An external crate can add a resolver with
`ComponentRegistry::register_ontology_resolver`. See
[configuration.md § Ontology](../configuration.md#ontology) for the full surface.

## Ontology mode

`ontology.mode` (`ONTOLOGY_MODE`) is Python's ontology mode:

- **`annotate`** (the default) only enriches the entities the ontology matches;
  everything extracted is kept.
- **`strict`** also drops every extracted entity the ontology does not ground:
  one whose type matches no class (including a class named at the end of its
  name's head noun phrase) and whose name matches no individual. The dropped
  entities' edges are dropped too, and one warning per run reports how many
  nodes and edges went. Chunks are stored and embedded either way, so chunk
  searches still find the dropped entities' text.
- Strict mode refuses a run, before any work, when the ontology loaded no class
  and no individual (often a mistyped `ontology.file_path`).
- Without an ontology, the mode has no effect.
- An unknown value warns and runs as `annotate`.

Per call, the mode can be overridden:

- in Rust, `CognifyConfig::ontology_mode` (`with_ontology_mode`);
- in the CLI, `--ontology-mode`;
- in every binding, the `ontologyMode` cognify / `addAndCognify` option
  (Python `opts={"ontology_mode": "strict"}`, or compat
  `cognify(config={"ontology_config": {"ontology_mode": "strict"}})`; TypeScript
  `{ ontologyMode: "strict" }`; Java `CognifyOptions.ontologyMode("strict")`;
  C `"ontologyMode"` in `opts_json`). See
  [bindings.md](../tools/bindings.md). The per-call mode applies to the
  configured ontology; upstream Python's compat `config` without an
  `ontology_resolver` uses no ontology, so its strict mode drops nothing there.

## Supported formats

Parsing uses the `sophia` family of crates and follows Python's
`RDFLibOntologyResolver`:

- **Uploads** accept the nine extensions Python accepts: `.owl`, `.rdf`, `.xml`
  (RDF/XML), `.ttl` (Turtle), `.n3` (N3), `.jsonld` (JSON-LD), `.nt`
  (N-Triples), `.nq` (N-Quads), `.trig` (TriG). Without a known extension the
  format comes from the MIME type (`application/rdf+xml`, `text/turtle`,
  `text/n3`, `application/ld+json`, …); anything else is rejected.
- **File paths** (`ontology.file_path`, `--ontology-file`) are parsed in the
  format rdflib's `guess_format` picks from the extension (the nine above, plus
  `.json`, `.json-ld`, `.nquads`); an unknown extension is read as Turtle. A
  file that exists but does not parse is an error, not skipped.
- **File objects** (readers, stored uploads) try formats in turn: the format
  recorded at upload, the filename's, the content type's, then
  `xml` → `turtle` → `n3` → `nt` → `json-ld` → `trig` → `nquads`. An object no
  format parses is skipped; when none parses, the load fails.

TriG and N-Quads contribute their default graph only. JSON-LD whose `@context`
names a remote document is not fetched, so it fails to parse. See
[`crates/ontology/`](../../crates/ontology/) and the fixtures under
`crates/ontology/tests/fixtures/`.

## Differences from rdflib

A few files rdflib reads do not load here:

- **N3 that uses rules or formulae** (`=`, `=>`, `{ … }`). N3 is read with the
  Turtle parser (sophia has no N3 parser), which covers N3 without them.
- **RDF/XML that is not UTF-8**, e.g. `<?xml version="1.0" encoding="ISO-8859-1"?>`.
- **TriX given by path** (`.trix`). There is no TriX parser, so the file is read
  as Turtle and fails.
- **XML that is not RDF/XML**, e.g. OWL/XML as Protégé saves it
  (`<Ontology xmlns="http://www.w3.org/2002/07/owl#"><Declaration><Class IRI="#Car"/>…`).
  rdflib's RDF/XML parser reads such a file as RDF anyway: one holding only
  declarations loads as blank-node classes, not as the `Car` it declares.
  Here the RDF/XML parser rejects it.

Since a file that does not parse is an error, a configured ontology in one of
these forms fails the run (and the startup of a server that builds its ontology
at startup). An uploaded `.n3` with rules or OWL/XML `.owl` uploads fine,
because upload checks only the extension or MIME type, and then fails the
cognify that names its key (`Failed to load ontology: …`).

## Pointers

- [`crates/ontology/`](../../crates/ontology/) — `OntologyResolver`, `RdfLibOntologyResolver`, `NoOpOntologyResolver`, `OntologyMode`.
- [`crates/cli/src/cli.rs`](../../crates/cli/src/cli.rs) — `--ontology-file`, `--ontology-mode`.
- [configuration.md](../configuration.md) — ontology env vars.
- [bindings.md](../tools/bindings.md) — the `ontologyMode` option.
- [operations.md](../operations.md) — cognify stage.
