# cognee-code-graph

The deterministic code graph: what an [enola](https://github.com/enola-labs/enola)
snapshot of a repository becomes in cognee's graph. A port of Python cognee's
`cognee/tasks/code_graph` at the parity pin **a59433e6b** (enola **0.5.1**).

It runs `enola --generate` on a repository, reads the snapshot it writes,
maps it to nodes and edges, and writes them to a graph. `load_code_graph`
does all four for one local repository.

## What it does

| Step | Function | Python |
|---|---|---|
| Read `.enola/` | `parse_enola_snapshot`, `ParsedSnapshot::read` | `enola.parse_enola_snapshot` |
| Reject an unknown artifact format | `validate_receipt` (`SUPPORTED_FORMAT_VERSIONS = [1]`) | `enola.validate_receipt` |
| Identity for incremental skip | `snapshot_identity` | `enola.snapshot_identity` |
| Facts to nodes | `map_facts_to_data_points` | `extract_code_graph.map_facts_to_data_points` |
| Relations to typed edges | `build_code_graph_edges` | `extract_code_graph.build_code_graph_edges` |
| Node identity | `fact_node_id(repo, kind, name)` | `extract_code_graph.fact_node_id` |
| Find the binary | `find_enola_binary` | `enola.find_enola_binary` |
| Run `enola --generate` | `run_enola_generate` | `enola.run_enola_generate` |
| Extract | `extract_code_graph` | `extract_code_graph.extract_code_graph` |
| Write nodes | `add_code_graph_data_points` | `extract_code_graph.add_code_graph_data_points` |
| Write edges, sweep, detag, stamp | `add_code_graph_edges` | `extract_code_graph.add_code_graph_edges` |
| Read the stamp | `stored_repository_state` | `extract_code_graph._stored_repository_state` |
| The whole load | `load_code_graph` | `extract_code_graph.get_code_graph_tasks` |
| The CODE_REPO cognify route | `extract_code_repo_graph` | `code_repo.extract_code_repo_graph` |
| The per-file CODE cognify route | `extract_code_file_graph`, `stage_code_file`, `staged_repo_name`, `detection_markers` | `code_files.extract_code_files_graph`, `_stage_code_file`, `_staged_repo_name`, `_DETECTION_MARKERS` |
| Run enola over a cluster | `render_cluster_config`, `run_enola_cluster` | `enola.render_cluster_config`, `enola.run_enola_cluster` |
| Snapshot a dataset's repositories | `snapshot_dataset_code_repos`, `resolve_member_labels`, `cluster_output_dir` | `cluster.snapshot_dataset_code_repos`, `cluster.resolve_member_labels`, `cluster.cluster_output_dir` |
| Load one member of a cluster | `load_cluster_member` | `get_code_graph_tasks(..., repo_scope=label, snapshot=...)` |

`parse_enola_snapshot` reads `facts.jsonl`. It also turns `insights.json`
findings into `insight` facts and `flows.json` entry points into `flow` facts.
A `flows.json` is read only when `receipt.json` vouches for it.

Facts stay plain JSON objects (`Fact = serde_json::Map`), as Python keeps them
as dicts. The mapping reads them key by key the way Python does, so a fact of
an unexpected shape degrades the same way in both SDKs: it is dropped, skipped
or partly read, and never fails the run.

## Running enola

enola is an external binary, and this is a production subprocess:

- **Which binary.** `code_graph.enola_path` (env `ENOLA_PATH`) names it; the
  file must exist. When it is empty, `enola` is looked up on `PATH` by the
  operating system when the process starts. This crate never reads the
  environment. A missing binary is `CodeGraphError::EnolaNotInstalled`
  (Python's `EnolaNotInstalledError`, HTTP 500). Python also looks in its
  own environment's scripts directory, where the `enola-cli` wheel installs
  the binary; Rust has no such directory.
- **How it runs.** `enola --generate <repo>`, with the repository as working
  directory (so a repo-local `mcp-arch.yaml` applies and the caller's never
  does), `ENOLA_NO_UPDATE_CHECK=1` and `ENOLA_NO_PROMPTS=1` on top of the
  inherited environment, stdin closed. enola writes `.enola/` inside the
  repository.
- **Failures.** A run longer than `code_graph.enola_timeout_secs` (default
  600) is killed. A timeout, a non-zero exit (with the last 2000 characters
  of stderr) or a run that leaves no `facts.jsonl` is
  `CodeGraphError::EnolaSnapshot` (Python's `EnolaSnapshotError`, HTTP 500).
  The child is spawned with `kill_on_drop`, so dropping the load's future
  kills it.
- **Remote repositories.** The section also holds `code_graph.clones_dir`
  (`COGNEE_REPOS_DIR`), which `cognee_ingestion::resolve_repo` reads to
  clone git URLs before they reach this crate (Python's `resolve_repo.py`).
  Whether it may clone them is the cognee-wide `allow_http_requests` setting
  (`ALLOW_HTTP_REQUESTS`; `code_graph.allow_http_requests` remains an alias):
  see `docs/configuration.md` § Outbound requests & local paths.

## Writing the graph

A load is incremental, as Python's is:

- **Unchanged snapshot.** `extract_code_graph` reads the repository node
  first. When it already carries this snapshot's id (`receipt.json`'s
  `snapshot_id`, else the hash of `facts.jsonl`) and the current mapping
  version, the snapshot is not mapped and nothing is written
  (`CodeGraphLoad::skipped`). Only an untagged repository is skipped: a tagged
  call, or a repository node that still carries a tag, always loads. A failed
  read of the stamp loads in full.
- **Nodes.** Writes are graph-only by default (no embedding call) and deltas
  against the graph: only the snapshot's own nodes are read (`get_nodes`). A fact node is
  written when the graph lacks it or its `fact_hash` changed; repository nodes
  are always written. Each written node goes through Python's storage walk: a
  `part_of` edge to its repository, and per node set a `NodeSet` node and a
  `belongs_to_set` edge, with Python's default edge properties
  (`edge_object_id`, `feedback_weight`, the fallback `edge_text`).
- **Vectors (opt-in, `index_vectors`).** Given a `CodeGraphVectors`
  (embedding engine, vector store, dataset), the nodes the write stored are
  then embedded, after their graph rows: each code node's `name` into
  `{type}_name` (`CodeSymbol_name`, `CodeRepository_name`, ...; a `NodeSet`
  indexes nothing), and the retrieval texts (`edge_text`, else the
  relationship name) of the structural edges written with them into
  `EdgeType_relationship_name`, as Python's `add_data_points(...,
  graph_only=False)` does (`index_code_graph_vectors`). Unchanged nodes are not
  re-embedded, and a skipped (unchanged) load embeds nothing, as in Python:
  nodes an earlier load wrote without vectors (a graph-only load, or one whose
  embed failed) stay without them until the repository is forgotten and
  remembered again with `index_vectors=true`. The typed
  relations below are never indexed, as in Python. Only
  `remember(content_type="code", index_vectors=true)` asks for this; the
  cognify routes are always graph-only.
- **Typed relations** (`calls`, `imports`, ...) the graph does not have yet
  are added with `add_edges`.
- **Stale sweep.** What earlier loads of the same repositories derived and
  this snapshot no longer does is removed: code nodes of the snapshot's
  repositories that are not in it, and edges between the snapshot's nodes
  that it no longer has (`delete_nodes`, `GraphDBTrait::delete_edge_triples`).
  Other repositories and non-code nodes are never touched.
- **Detag.** Node-set tags the repository's nodes carry but this call does
  not are removed: the `belongs_to_set` edges (by node-set id) and the names
  in the `belongs_to_set` property (by exact name).
- **Stamp.** Last, every repository of the snapshot is stamped with
  `last_snapshot_id`, `last_mapping_version`, `last_receipt` (the receipt
  projection) and `last_delta` (added, updated, unchanged and removed counts
  with up to 20 sample names each, `edges_added`, `edges_removed`,
  `node_set_detagged`). A load that fails before the stamp is never recorded
  as done, so it is not skipped next time.

Python reads the whole graph (`get_graph_data`) for the sweep and the detag.
Here one scoped read is taken instead, after the writes: the repositories'
nodes and their one-hop neighbourhood (`get_neighborhood(repos, 1)`). Every
code node of a repository has a `part_of` edge to it, so that read holds them
all, plus the node sets the repository belongs to and every edge among them.
A code node that lost its `part_of` edge outside this crate is not seen.

With a `CodeGraphLedger`, what a load writes is recorded in the relational
provenance ledger under the owning `Data` row, with the row set and timing
Python uses: the nodes the node write stores (new or changed facts and the
repository nodes) and the structural edges of their storage walk, before the
graph write (Python's `add_data_points`); and the typed relations the graph
did not have yet, right after they are written and only under a pipeline run
(Python's `add_code_graph_edges`). Unchanged nodes, edges the graph already had
and a skipped load record nothing. The row ids are the ones cognify uses
(`cognee_database::provenance_ids`), and an upsert keeps the run id of the row
it found, so rolling back a failed run removes only what that run created.

Recording typed edges only after their write, and only under a pipeline run,
is deliberate Python parity. A crash between the edge write and its ledger
write leaves typed edges no rollback or delete can find, and a load without a
`pipeline_run_id` never records its typed edges.

A node therefore belongs to the first owner that wrote it, as in Python
(`remember._store_repo` accepts the same): if a second owner (another
`Data` row or dataset) loads the same snapshot, its load finds the nodes
unchanged and records nothing, so deleting the first owner removes them. This
is a known limitation shared with Python. Python also leaves the second
dataset's stamps complete, so nothing rebuilds its graph. Rust adds one step:
on a shared graph store, a data-item or dataset delete of a code repository
also marks for rebuild every other dataset whose rows name the same
`repo_path`, so its next `cognify()` writes the graph again. A repository with
the same name at another path still shares node ids and is not marked, and a
memory-only forget marks no other dataset.

Rust also restores structural edges an earlier failed load did not write for
nodes the snapshot leaves unchanged (Python has no such step); those edges and
the node sets they point to are written by the run that restores them, so it
records them. The sweep leaves the ledger alone, as Python's does: a swept
node's rows stay with their owner, and deleting the owner later also removes
the node's vectors. Deleting a repository's `Data` row (`forget`) removes the
code graph it wrote through these rows and leaves other repositories' nodes,
and node sets they share, in place.

Python's graph-provenance mode (a graph marked for in-graph provenance skips
the relational node ledger) has no Rust counterpart: Rust always uses the
relational ledger.

## The CODE_REPO route

`add(<project dir>)` stores a code project as one repo manifest item
(`cognee_ingestion::code_repo`, Python's `resolve_code_repository`): a JSON
document naming the repository (`repo_path`) and its source files, stamped
`system_metadata.source = "code_repo"`. cognify routes that item to
`cognee_cognify::tasks::run_code_routes`, which reads the stored manifest and
calls `extract_code_repo_graph`: the repository directory must still exist
(`CodeGraphError::InvalidRepoItem` otherwise, Python's `ValueError`), and the
item's `external_metadata["node_set"]` tags every code node. The load runs in
the cognify run, so its ledger rows carry that run's id. A dataset holding
several repositories is loaded as one enola cluster instead (next section).

Python also invalidates its CODE retriever's snapshot cache after every
write; Rust has no such cache yet.

## The per-file CODE route

`add(<code file>)` stores a lone source file through `code_loader`
(`cognee_ingestion::loaders::code`), stamped `system_metadata.source =
"code"`. cognify routes the item to `run_code_routes`, which reads its stored
text (strict UTF-8, universal newlines, as Python's text mode reads it) and
calls `extract_code_file_graph` (Python's `code_files.py`). enola only accepts
directories, so the text is staged in a temporary `cognee_code_*` directory as
`<file name>_<data id>/<file name>` (`stage_code_file`): the original file
name keeps the extension enola detects the language by, and the directory
name is the repository's name, stable across re-adds of the row and unique per
row, so two `utils.py` files never share or sweep one repository. Plain
JavaScript (`.js`, `.jsx`) gets a `tsconfig.json` beside it, the one marker
enola needs (`detection_markers`); no manifest is ever fabricated. The standard
load runs on the staged directory, graph-only and untagged (an add's
`node_set` does not reach the nodes), with ledger rows under the item's row
and the run; the staging directory is removed afterwards. An item that is not
stamped as code fails with `CodeGraphError::InvalidCodeItem` (Python's
`ValueError`), a staging failure with `CodeGraphError::Staging`. Each file is
its own enola run, never part of the dataset's repository cluster.

cognify runs both code routes in one task. It is named after the route that
ran, so telemetry tells them apart as Python's two tasks do:
`extract_code_files_graph` when every code-routed item of the run is a code
file, `extract_code_repo_graph` when a repository is among them (a mixed run
included). `build_cognify_pipeline`, built before the items are known, always
names it `extract_code_repo_graph`.

## Datasets of several repositories: one enola cluster

A repository extracted on its own cannot see the others: a frontend's HTTP
call names a path, and only a snapshot that also covers the backend can say
which route serves it. A dataset is therefore one enola cluster (Python's
`cluster.py`):

- **One run.** `snapshot_dataset_code_repos` runs `enola --generate` once
  over the dataset's repositories (`run_enola_cluster`). The cluster config
  (`render_cluster_config`: the members' absolute paths as JSON strings, the
  output directory, history off) is piped on stdin (`/dev/stdin`; a temporary
  file on Windows), from the system temporary directory as working directory.
  enola writes the linked snapshot into every member's
  `.enola-<dataset_id>` (`cluster_output_dir`), so datasets sharing a clone
  never overwrite each other's snapshot. The budget is the per-repository
  timeout times the members, capped at one hour, never below one
  repository's (`cluster_enola_timeout`).
- **Labels.** Each member is loaded by the repository label its facts carry
  (`resolve_member_labels`): the one enola wrote into the member's
  `snapshot.meta.json` for this snapshot, else derived from its git remote or
  directory name. Members that cannot be told apart, or fewer than two
  existing directories, are no cluster: each repository then runs on its own.
- **Member loads.** `load_cluster_member` loads one member from the snapshot
  parsed once (edges resolved once) under its own `Data` row: only its facts
  are mapped, its own repository node is read for the unchanged-snapshot skip
  and stamped, and only the edges touching it whose other end is already in
  the graph are written, so the edge between two members is written by
  whichever loads second. The stale sweep covers the whole snapshot; the
  detag only the member's nodes.

Who forms the cluster lives in `cognee_cognify::code_cluster`: cognify's
CODE_REPO route loads every member from the run's first repo item
(`load_dataset_cluster`); `remember(content_type="code")` rebuilds the
dataset's other repositories with the new ones (`plan_dataset_refresh`,
`refresh_dataset_code_graph`), past five of them only marking the rest for
the next `cognify()`. A data-item delete of a repository whose dataset
survives drops the `cognify_pipeline` and `code_graph_pipeline` stamps of the
dataset's other repositories, so the next `cognify()` re-extracts the cluster
(Python's `mark_dataset_code_repos_for_rebuild`, in
`cognee_delete::code_repo_rebuild`). On a shared graph store a data-item or
dataset delete also marks the code repositories of every other dataset whose
rows name the deleted repository's `repo_path` (Rust-only, see the ledger
section). No other row's
stamps change.

## Querying the graph: the CODE search engine

`cognee_code_graph::query` is the engine behind the `CODE` search type
(`cognee-search`'s `CodeRetriever`): deterministic queries over a dataset's
code graph, with no LLM, embedding or vector search. A port of Python's
`cognee/modules/retrieval/code_retriever.py`, `code_search_index.py` and
`code_graph_diagram.py` at the same pin.

| Piece | Rust | Python |
|---|---|---|
| Read the code subgraph | `load_code_graph_snapshot` (`get_filtered_graph_data` over the 14 fact types and `CodeRepository`) | `CodeRetriever._snapshot` |
| Indexes, adjacency, flows | `CodeGraphSnapshot` | `_CodeGraphSnapshot` |
| Backend values as JSON | `normalize_value`, `normalize_properties`, `scalar_text`, `json_key` | `_normalize_value`, `_normalize_properties`, `_scalar_text`, `_json_key` |
| Text search | `CodeSearchIndex`, `tokenize`, `query_terms`, `CodeGraphSnapshot::text_matches` | `code_search_index.py`, `_text_matches` |
| Snapshot cache | `CodeGraphSnapshotCache`, `code_graph_snapshot_cache`, `invalidate_code_graph_snapshots` | `_CodeGraphSnapshotCache`, `invalidate_code_graph_snapshot_cache` |
| Operation and diagram validation | `CodeRequest::parse` | `CodeRetriever.__init__`, `_diagram_format` |
| Run an operation | `run_code_operation` | `CodeRetriever.get_retrieved_objects` |
| Diagrams | `render_result_diagram`, `collect_diagram_graph`, `render_mermaid`, `render_dot` | `code_graph_diagram.py` |
| Errors | `CodeQueryError` (`code`, `param`, `class`) | `CodeSearchValidationError`, `CodeSeedNotFoundError`, `CodeGraphUnavailableError` |

**Snapshot.** Nodes are normalized as Python reads them: a string that starts
with `{` or `[` and parses is JSON (Ladybug returns stored dicts as text), a
nested `properties` object (or its JSON text) is flattened under the
top-level keys, and a `doc` that is null or blank is dropped. Repository and
flow nodes are held aside; everything else is indexed once (by type, name,
file, repo, enola id and property, declarations, docs, test code, flow
members) and the text index is built on first use. Sort orders compare
Python's `str()` of each field and casefold names (`pyjson::casefold`, Python's
`str.casefold`, not `to_lowercase`).

**Operations.** All fifteen of Python's operations run here, with Python's
keys, ordering, defaults, bounds and argument-error precedence:

| Operation | What it answers | Bounds (default, max) |
|---|---|---|
| `query_facts` | facts matching structured filters, paged | `limit` 100, 500 |
| `explore` (the default) | one seed's neighbourhood, both ways; `focus` carries its relations | `max_depth` 1, 2; `max_nodes` 100, 500 |
| `traverse` | a walk from several seeds, forward by default; a reverse walk from a type also starts from its methods and constructor (`type_rollup`) | `max_depth` 5, 20; `max_nodes` 100, 500 |
| `find_path` | the shortest forward path, neighbours in node order; a type target is reached through its members too (`target_rollup`, reported as `matched_to`) | `max_depth` 10, 20 |
| `impact_analysis` | dependents by depth, `total_dependents` past the display cap, `cross_repo_impact`, a summary line, optional `forward_dependencies` | `max_depth` 3, 10; `max_nodes` 200, 500 |
| `insights` | explainer findings with their evidence, by confidence, paged; `by_source` | `limit` 50, 500 |
| `architecture` | modules and the routes, storage and services they declare, other edges rolled up to module edges with a `count`; best-connected first | `max_nodes` 80, 300 |
| `neighbors`, `subgraph` | every edge of one fact; the graph around up to 20 seeds | see `capabilities.limits` |
| `delta`, `capabilities` | the last ingestion's changes; what the build and graph hold (`operations` is all fifteen, sorted, and `limits` the navigation bounds) | — |
| `search` | facts and flows ranked against free text (`text`, `query`, `q`); `kinds` (symbol, route, flow, module, storage, service by default; `all`), `repo`, `file_prefix`, `include_tests` | `limit` 10, 50 |
| `flows` | Enola's flows: `list` (ranked, `mechanism`, `include_side`), `show` (one flow and its stages, by id, Enola id or name), `through` (the flows whose calls reach a symbol, with `via` and `distance`) | `limit` 20, 50 |
| `hubs` | the most connected facts, containment edges left out; test code neither listed nor counted unless `include_tests` | `limit` 20, 100 |
| `ask` | evidence for a question: seeds, up to three flows, the seeds' one-hop neighbourhood (callers, callees, route links, the rest), file:line citations, `coverage` (docs, flows, unresolved calls, cuts, notes) and `next` follow-up queries | `max_seeds` 5, 10; `max_nodes` 60, 200; `max_citations` 25, 60 |

The default operation, as in Python, is `explore`.

**Text search.** `query::text_index` is `code_search_index.py`: the
tokenizer (alphanumeric runs split at camelCase and acronym boundaries,
lowercased, stopwords and one-letter tokens dropped), the light suffix
stemmer (`validate`, `validation`, `validator` -> `valid`) and the
field-weighted BM25 index (name 3, doc 2, file 1, summary 1; k1 1.2, b 0.75;
idf `ln(1 + (N - df + 0.5) / (df + 0.5))`; per-field term frequency capped at
255). Sums run in Python's order, so scores are the same floats; an exact
name (+5) or short name (+2.5) match adds a bonus, and scores are rounded to
four places with `pyjson::py_round`, Python's `round` (ties of the binary
value go to even). Python memoizes `_run_terms` with an `lru_cache`; here the
index is built once per snapshot, which is what that cache speeds up. A
dataset without a code graph answers `flows` and `ask` with `no_code_graph`,
one without flows answers `flows` with `feature_unavailable` (param
`operation`): both are per-dataset misses, as in Python.

**Diagrams.** `diagram` (`true` or `"mermaid"`, `"dot"`, `false`) attaches
`{"format", "source", "nodes", "edges"}` to the result as its last key, the
source rendered byte for byte as Python's `code_graph_diagram.py` renders it:
a Mermaid `flowchart LR` (YAML front-matter title, entity-escaped labels,
shapes by fact kind, one subgraph per repository when there are several,
`x<count>` on rolled-up edges, the focus/seeds/path highlighted) or a
Graphviz `digraph` with the same grouping. `architecture` draws Mermaid
unless told `false`; `delta` has no graph, so its diagram has a null
`source` and a `note`; the five undrawable operations (`capabilities`,
`search`, `flows`, `hubs`, `ask`) reject a diagram with `invalid_argument`.

**Errors.** Every error carries Python's message, `error_code`
(`unknown_operation`, `invalid_argument`, `not_found`, `ambiguous`,
`no_code_graph`, `feature_unavailable`) and `error_param`.
`CodeQueryError::is_seed_miss` is Python's `CodeSeedNotFoundError` family: a
multi-dataset search reports such an error as that dataset's result.

**Cache.** One process-wide cache (`code_graph_snapshot_cache`), keyed by the
dataset scope (`cognee_models::dataset_scope::current_dataset`, empty outside
one) and the graph engine, bounded by `code_graph.snapshot_cache_max_entries`
(16) and `code_graph.snapshot_cache_ttl_secs` (60). Loads are single-flight
per key; an invalidation that overlaps a load makes its callers load again.
`add_code_graph_data_points` and `add_code_graph_edges` invalidate the
dataset they wrote (from the ledger owner, else the current dataset scope,
else every entry), whatever their outcome, as Python's `finally` does. Two
divergences, both towards fresher answers: invalidating a dataset also
invalidates the unscoped entries (the shared store holds every dataset), and
`cognee-delete` invalidates on every delete or forget, where Python
invalidates only when a code repository is deleted from a surviving dataset;
`prune` with `graph` clears the cache too.

**Goldens.** `tests/code_query_goldens.rs` runs 225 cases (every
implemented operation and its seed misses, ambiguities, bounds and argument
errors, every validation message, the adapter quirks above, 36 diagrams in
both formats) over `tests/fixtures/code_search/graph.json` and the graphs of
Python's `code_retriever_test.py` (`graph_widget.json`, `graph_insights.json`,
`graph_architecture.json`, `graph_bare_constructor.json`), and compares
results (key order included), context text and errors with what Python's
retriever returned (`goldens.json`); `diagrams.json` holds Python's
`render_mermaid` / `render_dot` output for direct calls (every shape and
escape). All are written by `scripts/generate_code_search_goldens.py`,
which loads Python's retriever from a checkout at the pin (a `git archive` of
`cognee/modules/retrieval/` is enough) with nothing but the standard
library.
`tests/code_query_ingested.rs` queries a graph this crate's writer loaded and
checks the writer's invalidation.

## Nodes

There are 15 node types. `CodeRepository` is one. The other 14 are
`CodeModule`, `CodeSymbol`, `ApiEndpoint`, `StorageResource`,
`ExternalDependency`, `CodeService`, `CodeTestReference`, `CodeFileReference`,
`CodeInsight`, `CodeFlow`, `CodeIntent`, `CodeExtractionAccount`,
`CodeAssociation` and `CodeLintFinding`. They share one struct,
`CodeGraphEntity`. Its `base.data_type` is the Python class name, so the stored
`type` is the same in both SDKs. Every node indexes `["name"]`.

`CodeNode::graph_properties()` gives a node's properties as Python's graph
node carries them:

- `part_of` is not a property. Python stores it as a `part_of` edge to the
  repository; here it is `CodeGraphEntity::part_of`, for the writer to turn
  into that edge.
- `belongs_to_set` holds the node-set names. The `DataPoint` itself carries
  `NodeSet` entries (`{"id", "name", "type"}`), as the document pipeline does.

## Parity

Node ids, `fact_hash` values, descriptions and edges are byte-identical to
Python's. `fact_hash` is a SHA-256 over Python's `json.dumps(..., sort_keys=True)`,
so `pyjson` reproduces Python's JSON text: separators, `ensure_ascii` escapes
and `float.__repr__`. It also reads numbers as Python's `json.loads` does: a
bare `-0` in `facts.jsonl`, `receipt.json`, `insights.json` or `flows.json` is
the integer `0` (serde_json alone reads the float `-0.0`), while `-0.0` stays
a float; the `facts.jsonl` digest is taken over the bytes as written. Messages
that quote a value use Python's `repr` (`pyjson::py_repr`: quote choice,
escapes, lists and dicts) or, where Python formats with `%s`, its `str`.

`tests/golden.rs` compares the whole output with what Python produced for the
snapshots under `tests/fixtures/snapshots/`, untagged and tagged
(`node_set=["team-a", "shared"]`): `basic` and `docs_and_flows` are Python's
fixtures, `insights`, `all_kinds` and `cluster` are written here (insight
evidence by `fact_id`, name and bare file, every remaining fact kind, odd
props, two repositories with relations that do not resolve). Each node is
compared field for field, None fields included, with its `part_of` repository
and `belongs_to_set` points, in the order Python returns the nodes; a
difference the port makes on purpose is listed in the test's
`ALLOWED_DIFFERENCES`, with its entry below. To regenerate the goldens, run
this with an interpreter that has Python cognee installed at the pin:

```bash
python3 scripts/generate_code_graph_goldens.py \
    <python-cognee>/cognee/tests/unit/tasks/code_graph/fixtures
```

The other test files port Python's unit tests for these functions. Python's
own golden hashes are among them.

`tests/load.rs` runs the whole load with a stand-in enola
(`tests/fixtures/bin/enola`, a shell script that copies a snapshot fixture)
and compares the graph it writes with the same goldens. Its ignored test runs
a real enola 0.5.1 on Python's e2e fixture (`tests/fixtures/code_repo_fixture`)
and checks Python's known answers:

```bash
ENOLA_PATH=/path/to/enola cargo test -p cognee-code-graph --test load -- --ignored
```

Known differences from Python, all on input enola does not write:

- **Non-standard JSON numbers.** `facts.jsonl` lines holding `NaN`/`Infinity`
  are skipped as corrupt; Python reads them. Integers beyond 64 bits are read
  as floats, so their hash differs.
- **Lone surrogate escapes.** A JSON string holding an unpaired `\ud800`-style
  escape is rejected (its `facts.jsonl` line is skipped as corrupt); Python
  reads it into a `str`.
- **Non-UTF-8 files.** A non-UTF-8 `receipt.json` or `insights.json` is
  ignored with a warning; Python raises. A non-UTF-8 `facts.jsonl` is an
  `EnolaSnapshot` error here; Python raises a bare `UnicodeDecodeError`.
- **Non-iterable `relations`.** A numeric `relations` value counts as no
  relations; Python raises `TypeError`.
- **`symbol_kind: null` on a symbol.** It is not serialised; Python's node
  stores it as `null`.
- **Unset `DataPoint` fields are not serialised.** A node's unset
  `source_pipeline`, `source_task`, `source_node_set`, `source_user` and
  `source_content_hash` are left out, and Rust's `DataPoint` has no
  `ontology_uri`; Python's node holds `null` for each.
- **`updated_at` at a whole second.** An edge's `updated_at` always carries
  six fractional digits; Python's `isoformat()` drops the fraction when the
  microseconds are 0 (one write in a million).
- **`repr` of characters newer than Python's Unicode.** `str.isprintable` is
  read from Unicode 17 tables; Python 3.12 has Unicode 15.0, so a character
  assigned since is escaped by Python and printed here.

### Tests that need a POSIX shell

The fake-enola suites (`tests/load.rs`, `tests/cluster.rs` and
`cognee-cognify`'s `tests/code_repo_route.rs`) are `#![cfg(unix)]` on
purpose: the stand-in enola is a shell script, and CI has no Windows test
runner. So Windows' temporary-file path for the cluster config (it has no
`/dev/stdin`) is not covered by a test. `run_enola` itself is unit-tested in
`runner.rs` without enola or `PATH`: a program that cannot exist is
`EnolaNotInstalled`, a removed working directory `EnolaSnapshot`.
