# cognee-delete

Cascading deletion of data and datasets across all cognee backends (relational DB → graph DB → vector DB → file storage), with dry-run previews and permission-checked variants.

It also owns the **run sweep** (`RunSweeper`): removing the graph nodes, vector points and ownership rows a single pipeline run created in a dataset — optionally narrowed to a set of data items — and clearing those items' cognify completion markers. Same artifact-deletion path as dataset delete, different selection.

Every delete reports what it removed per store: graph nodes, graph edges (`deleted_graph_edges`, Python's receipt `deleted_edges`: the distinct `(source, target, relationship)` edges that leave the graph, with a deleted endpoint or removed directly), vector points, and ownership rows. `DeleteService::preview` predicts them with the same selection; for a data-item scope it predicts the graph edges but not yet the graph nodes or vector points (SDK-1383). Several datasets deleted together are previewed one after the other, as they run. Without a graph database no edge is removed, and none is previewed or reported. The run sweep reports `graph_edges_deleted` over its own unclaimed rows only: those no row outside the run names whose edge leaves the graph. Unlike a dataset delete, it does not count an edge whose row another run shares that cascades with a node the sweep deletes.

## Graph edges between surviving entities

In a shared store, an edge can lose its last owner while both of its endpoints stay, because another dataset or document still names them (dataset A says Alice works at Acme; dataset B names Alice and Acme, but not that relation). The dataset delete, the data delete and the run sweep remove such an edge directly (`delete_unowned_edges` → `GraphDBTrait::delete_edge_triples`) when the last *per-document* ledger row naming its triple goes, like Python's graph-provenance delete removes an edge with its last source ref (SDK-1694 O6, SDK-1565). Its `EdgeType` point goes with it unless a surviving row still produces the same text; an edge that stays in the graph keeps its point. The text weighed is the row's own and, for a row that records none (its document found the edge already in the graph, so cognify stamped no `edge_text` on it), the one the graph edge carries, read before the edge goes, as Python's `_cleanup_orphaned_edge_types` takes it from the edge.

Deliberate differences from Python:

- **Older ledger rows leave the edge until an endpoint goes.** Only a row cognify writes per producing document (a real `data_id`, folded into the row id: `written_per_document`) says who still holds an edge. These rows do not, so a delete removes their edge only together with an endpoint, never directly:
  - rows with a nil `data_id` (hand-built or pre-O6 structural rows);
  - rows Python wrote, keyed on the edge alone, so the first writer's row is the only one (`upsert_edges` with `on_conflict_do_nothing`);
  - Rust rows from before per-document row ids, which kept one row per edge too.

  On such a store the edge can outlive the dataset that produced it, as it did in every Rust delete before O6, until a later delete takes one of its endpoints.
- **Ontology edges stay until an endpoint goes.** A row of an ontology edge (`ontology_valid` true) never removes its edge directly, although cognify writes one per looking-up document since SDK-1694 O5a. Before O5a an ontology edge got one row, from its first writer, keyed per document whenever both endpoints came from one document, and a later document whose ontology lookup produced the edge again got none; deleting the first document would have taken an edge the later one still produces. Such a row looks like an O5a row, so no ontology row is trusted: an ontology edge only the deleted document's lookup produced outlives it while both endpoints stay (Python removes it with its last source ref). One pre-O5a shape remains: an edge one document *extracted* and a later one produced only through its ontology lookup has the extracting document's row alone, and that row goes with it.
- **Rows from another tenant are reported, not removed.** A row's id folds in its writer's tenant, which the row does not store. A delete tries no tenant and the dataset's own; a row that names a document but matches neither key under them was written under another tenant, and its edge stays until an endpoint goes. The delete and the run sweep add one warning that counts those edges (per graph edge, not per row). A dataset lookup that fails is an error, not a narrower guess: the delete or sweep stops before it removes that dataset's (or run's) artifacts, so it can be retried. Storing the tenant on the row would need a ledger migration and is not done.
- **`delete_edge_triples` has a working default.** Python's interface default raises `UnsupportedProvenanceCapability`, because its callers fall back to the ledger delete path, which removes nodes only. Rust has one delete path, so the trait default deletes each source node, re-adds it and restores its other edges; every adapter shipped here overrides it with a direct delete. See the method's doc comment.

Part of [cognee-rs](https://github.com/topoteretes/cognee-rs) — see the [project README](../../README.md) for an architecture overview and how the pieces fit together.

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
