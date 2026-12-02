# cognee-delete

Cascading deletion of data and datasets across all cognee backends (relational DB → graph DB → vector DB → file storage), with dry-run previews and permission-checked variants.

It also owns the **run sweep** (`RunSweeper`): removing the graph nodes, vector points and ownership rows a single pipeline run created in a dataset — optionally narrowed to a set of data items — and clearing those items' cognify completion markers. Same artifact-deletion path as dataset delete, different selection.

Every delete reports what it removed per store: graph nodes, graph edges (`deleted_graph_edges`, Python's receipt `deleted_edges`: the distinct `(source, target, relationship)` edges that leave the graph, with a deleted endpoint or removed directly), vector points, and ownership rows. `DeleteService::preview` predicts them with the same selection; for a data-item scope it predicts the graph edges but not yet the graph nodes or vector points (SDK-1383). Several datasets deleted together are previewed one after the other, as they run. Without a graph database no edge is removed, and none is previewed or reported. The run sweep reports `graph_edges_deleted` over its own unclaimed rows only: those no row outside the run names whose edge leaves the graph. Unlike a dataset delete, it does not count an edge whose row another run shares that cascades with a node the sweep deletes.

Part of [cognee-rs](https://github.com/topoteretes/cognee-rs) — see the [project README](../../README.md) for an architecture overview and how the pieces fit together.

## License

Dual-licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), at your option.
