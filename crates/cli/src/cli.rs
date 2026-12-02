use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::config_store::Settings;

#[derive(Debug, Parser)]
#[command(name = "cognee-cli", version)]
#[command(about = "Cognee CLI - Manage your knowledge graphs and cognitive processing pipelines.")]
pub struct Cli {
    #[arg(long)]
    pub debug: bool,

    /// Turn product analytics off for this invocation. Same effect as
    /// `TELEMETRY_DISABLED=1`; wins over the environment either way.
    #[arg(long, global = true)]
    pub no_telemetry: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    Add(AddArgs),
    Cognify(CognifyArgs),
    #[command(name = "add-and-cognify")]
    AddAndCognify(AddAndCognifyArgs),
    Search(SearchArgs),
    Remember(RememberArgs),
    Recall(RecallArgs),
    Forget(ForgetArgs),
    Update(UpdateArgs),
    Improve(ImproveArgs),
    Delete(DeleteArgs),
    Export(ExportArgs),
    #[command(name = "vector-reindex")]
    VectorReindex(VectorReindexArgs),
    #[command(name = "edge-reindex")]
    EdgeReindex(EdgeReindexArgs),
    Config(ConfigArgs),
    #[command(name = "run-sequence")]
    RunSequence(RunSequenceArgs),
    #[cfg(feature = "visualization")]
    Visualize(VisualizeArgs),
    #[cfg(feature = "bench")]
    Bench(BenchArgs),
}

impl Commands {
    /// The `--llm-max-retries` value carried by whichever subcommand was parsed.
    ///
    /// The flag exists on the three subcommands that drive LLM work. It was
    /// declared on all three from the start but read by nothing, so passing it
    /// silently did nothing while `LLM_MAX_RETRIES` worked — the sibling
    /// `--llm-max-parallel-requests` was wired, this one was missed (SDK-511).
    ///
    /// Returned rather than applied, so each entry point can fold it in at the
    /// point that suits it: `main::run` writes it into `Settings` before
    /// `ConfigManager` exists, while `run_sequence` — whose steps never reach
    /// `main::run` — goes through `ConfigManager::set_llm_max_retries` per step.
    ///
    /// Folding it in up front is preferred where possible. Not because a later
    /// change could not take effect (it can: the setter bumps the config version
    /// and `ComponentManager` rebuilds affected components on next access), but
    /// because that rebuild discards every warm component, which is wasteful
    /// when the value was known before anything was built.
    pub fn llm_max_retries_override(&self) -> Option<u32> {
        match self {
            Commands::Cognify(args) => args.llm_max_retries,
            Commands::AddAndCognify(args) => args.llm_max_retries,
            Commands::Search(args) => args.llm_max_retries,
            // `remember` / `recall` / `improve` also drive LLM work
            // but do not declare the flag. Adding it to them is a separate
            // change — this one wires the flag that already exists. `RunSequence`
            // is `None` by design: its steps carry their own flags and are
            // folded in per step by `run_sequence::run`.
            _ => None,
        }
    }

    /// Fold this invocation's settings-valued flags over `settings`, so a flag
    /// outranks config and env for the run it was passed on.
    ///
    /// Currently one field. `--llm-max-parallel-requests` is deliberately *not*
    /// here: it is resolved per command into `CognifyConfig` rather than into
    /// `Settings`, so it never needed to reach the shared config at all. Flags
    /// that do belong in `Settings` should be added here rather than growing a
    /// second mechanism.
    ///
    /// Lives here rather than in `main` so it is reachable from tests: the
    /// binary's own `run()` cannot be called from the test harness, and the bug
    /// this fixes was precisely a flag that parsed correctly and then reached
    /// nothing. A test that only checks parsing would have passed against it.
    ///
    /// Call before building `ConfigManager` — see `llm_max_retries_override`.
    pub fn apply_overrides(&self, settings: &mut Settings) {
        if let Some(retries) = self.llm_max_retries_override() {
            settings
                .sections
                .insert("llm.max_retries".to_string(), serde_json::json!(retries));
        }
    }
}

/// Arguments for `cognee-cli bench` — the performance orchestrator driver.
///
/// Mirrors the Python `bench_cognee.py` flags so the same orchestrator
/// (`statistics_percentile_report.py`) can drive either SDK and reuse the
/// reporter unchanged. Runs the full `prune → setup → add → cognify → search`
/// pipeline once, timing each phase, and writes the result JSON to `--output`.
#[cfg(feature = "bench")]
#[derive(Debug, Args)]
pub struct BenchArgs {
    /// JSON corpus file: an array of `{title, content, references}` objects.
    #[arg(long = "memories")]
    pub memories: String,

    /// Cassette path for the replay mock LLM (used when `--mock-llm` is set).
    #[arg(long = "mock-memories")]
    pub mock_memories: Option<String>,

    /// LLM model (default: configured/env value).
    #[arg(long = "llm-model")]
    pub llm_model: Option<String>,

    /// LLM provider (default: configured/env value).
    #[arg(long = "llm-provider")]
    pub llm_provider: Option<String>,

    /// Embedding model (default: configured/env value).
    #[arg(long = "embedding-model")]
    pub embedding_model: Option<String>,

    /// Embedding provider (default: configured/env value).
    #[arg(long = "embedding-provider")]
    pub embedding_provider: Option<String>,

    /// Embedding dimensions (default: configured/env value).
    #[arg(long = "embedding-dims")]
    pub embedding_dims: Option<u32>,

    /// Limit the number of memories loaded from the corpus (default: all).
    #[arg(long = "num-memories")]
    pub num_memories: Option<usize>,

    /// Use the deterministic mock LLM + mock embeddings instead of real APIs.
    #[arg(long = "mock-llm", default_value_t = false)]
    pub mock_llm: bool,

    /// Dataset name to add/cognify/search against.
    #[arg(long = "dataset-name", default_value = "bench_memories")]
    pub dataset_name: String,

    /// Write the result JSON to this file.
    #[arg(long = "output", short = 'o')]
    pub output: Option<String>,

    /// Directory to write per-phase profiles into (a flamegraph SVG plus a
    /// span-timing JSON per phase). Only honoured when built with
    /// `--features profiling`. Ignored otherwise.
    #[arg(long = "profile-dir")]
    pub profile_dir: Option<String>,

    /// Minimum node count cognify must produce (stale-cassette guard). A run
    /// over a non-empty corpus always requires a non-empty graph. Pass a higher
    /// value to assert the recorded baseline. The default of 0 only checks that
    /// the graph is non-empty.
    #[arg(long = "min-graph-nodes", default_value_t = 0)]
    pub min_graph_nodes: u64,
}

/// Arguments for `cognee-cli export` — write the graph as a COGX archive.
///
/// The archive is what Python cognee re-imports, either locally via
/// `cognee.remember(COGXArchiveSource(path))` or over HTTP by POSTing the
/// packed tarball to `/api/v1/remember` with `content_type=cogx-archive`.
#[derive(Debug, Args)]
pub struct ExportArgs {
    /// Destination directory for the archive. Defaults to
    /// `<dataset>_cogx` in the working directory.
    #[arg(long = "output", short = 'o')]
    pub output: Option<String>,

    /// Dataset name recorded in the manifest note and used for the default
    /// output path. Does not filter the graph: cognee-rs has no per-dataset
    /// graph partition, so the whole store is exported either way.
    #[arg(long = "dataset", short = 'd')]
    pub dataset: Option<String>,

    /// Also write `<output>.cogx.tar.gz`, the form Python's remember
    /// endpoint accepts as an upload.
    #[arg(long = "pack")]
    pub pack: bool,

    /// Export format. Only `cogx` round-trips into Python.
    #[arg(long = "format", default_value = "cogx")]
    pub format: String,
}

#[cfg(feature = "visualization")]
#[derive(Debug, Args)]
pub struct VisualizeArgs {
    /// Destination HTML file. If omitted, writes to `~/graph_visualization.html`.
    #[arg(long = "output", short = 'o')]
    pub output: Option<String>,

    /// Dataset to render, by name or id; defaults to `default_dataset_name`
    /// (Python's `visualize_graph(dataset=DEFAULT_DATASET_NAME)`). With
    /// per-dataset storage (`ENABLE_BACKEND_ACCESS_CONTROL`) the graph is that
    /// dataset's own and the dataset must exist; over the shared store every
    /// dataset's graph is rendered, as before.
    #[arg(long = "dataset", short = 'd')]
    pub dataset: Option<String>,

    /// Tenant the dataset belongs to (strict tenant equality, as for `add`).
    #[arg(long = "tenant-id")]
    pub tenant_id: Option<String>,
}

/// Build the ANN index on every vector collection that is missing one.
///
/// pgvector only: the index is created alongside the collection, so a
/// collection can end up without one either by predating the index entirely or
/// by having its best-effort creation fail (pgvector too old for the `hnsw`
/// access method, a restricted role, too little `maintenance_work_mem`) — which
/// is logged and then continues, so the collection is usable and silently slow.
/// Every other backend has no such index and this is a no-op there.
///
/// Takes no flags on purpose: there is nothing here only the operator can
/// decide. The build is online (`CREATE INDEX
/// CONCURRENTLY`), idempotent, and touches nothing that already has a usable
/// index — so a report-first mode would ask for a second invocation to reach
/// the same end state. Choosing *when* to pay for it is the whole reason this
/// is a command rather than something startup does.
#[derive(Debug, Args)]
pub struct VectorReindexArgs {}

/// Report, and optionally repair, graph edges whose `EdgeType` vector row is
/// missing.
///
/// A run killed between cognify's graph write and its vector write leaves edges
/// in the graph with no `EdgeType_relationship_name` point. Retrying does not
/// fix it: the retry finds the edge already in the graph and routes it into the
/// claim-only bucket, which is never vector-indexed. The rollback sweeper only
/// runs on in-process failures, so a SIGKILL reaches none of it.
///
/// Distinct from `vector-reindex`, which shares only the word. That command
/// builds the pgvector ANN *index structure* over rows that already exist: it
/// embeds nothing, writes no rows, is pgvector-only, and is flagless because
/// there is nothing for an operator to decide. This one creates rows that do not
/// exist, on every backend, and bills an embedding per row — so the two differ in
/// what they touch, what they cost, and who decides. Folding this in as a flag
/// would have made a free structural rebuild and a metered re-embedding share one
/// name.
///
/// Reporting is the default, and unlike `vector-reindex` that is not a wasted
/// invocation: orphan-ness is decided by an id lookup, so the count costs a few
/// key probes while applying costs an embedding per missing row.
///
/// The reported count is not a crash-damage count. It is every edge type the
/// graph implies but the collection lacks, and cognify builds `EdgeType` rows
/// only from LLM-extracted edges — so the structural families (`is_part_of`,
/// `contains`, `made_from`) and the DLT foreign-key edges have no row on a graph
/// that never crashed either. Expect a small constant floor, with real crash
/// orphans (long, sentence-shaped edge descriptions) on top of it. `--apply`
/// writes the floor too, which makes those edges rankable instead of always
/// taking the distance penalty — the same end state as Python's whole-graph
/// `index_graph_edges`.
///
/// The scan itself is always whole-graph and is not streamed — it loads every
/// node and edge into memory before the first probe, in both modes. `--limit`
/// and `--resume-after` bound the embedding work, not that read, so size a run
/// on a large store by the graph, not by the limit.
#[derive(Debug, Args)]
pub struct EdgeReindexArgs {
    /// Write the missing points. Without this, the command only reports.
    #[arg(long = "apply", default_value_t = false)]
    pub apply: bool,

    /// NOT a filter: a label stamped on written points. The scan is always the
    /// whole graph.
    ///
    /// The summary line above is the one `-h` shows, and it has to carry the
    /// warning on its own: a `--dataset-id` that reads like a scope is the trap
    /// this flag is one typo away from being, and an operator who believes it
    /// scoped the scan would read a whole-graph orphan count as their dataset's.
    ///
    /// Narrowing is not achievable, not merely unimplemented. The graph store is
    /// not partitioned by dataset, cognify's edge properties carry no dataset,
    /// and the point id is hashed from the edge's retrieval text alone — so one
    /// row is shared by every dataset holding an edge with that text, and there
    /// is no per-dataset row to repair in the first place. Omit it to write the
    /// rows dataset-less, which is what Python's whole-graph repair does.
    #[arg(long = "dataset-id")]
    pub dataset_id: Option<String>,

    /// Stop after writing this many points, reporting the cursor to resume from.
    ///
    /// Bounds writes only, so it has no effect without `--apply` — a report
    /// writes nothing to cap. It does not bound the graph read, which is
    /// whole-graph either way.
    /// A limit of `0` is rejected rather than silently doing nothing: it would
    /// report no cursor to resume from, so there would be no way to continue.
    #[arg(long = "limit", value_parser = clap::value_parser!(u64).range(1..))]
    pub limit: Option<u64>,

    /// Resume an interrupted run: skip every retrieval text up to and including
    /// this one. Pass the cursor the previous run reported.
    ///
    /// It narrows the *report* as well as the writes, so a run carrying it
    /// reports the orphans after the cursor, not the graph's total.
    #[arg(long = "resume-after")]
    pub resume_after: Option<String>,
}

#[derive(Debug, Args)]
pub struct AddArgs {
    #[arg(required = true)]
    pub data: Vec<String>,

    /// Dataset name; defaults to the `default_dataset_name` setting
    /// (`COGNEE_DEFAULT_DATASET_NAME`, default `main_dataset`).
    #[arg(long = "dataset-name", short = 'd')]
    pub dataset_name: Option<String>,

    #[arg(long = "tenant-id")]
    pub tenant_id: Option<String>,
}

/// `--chunker`: Python's `CHUNKER_CHOICES` (`cognee/cli/config.py`) plus the
/// JSON-list chunker. Each maps onto a [`cognee::cognify::ChunkStrategy`].
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ChunkerArg {
    /// Paragraph chunking (Python's default `TextChunker`).
    #[value(name = "TextChunker")]
    Text,
    /// Recursive splitting, 1024 words with `chunk_overlap` words of overlap.
    #[value(name = "LangchainChunker")]
    Langchain,
    /// Row chunking of `key: value` rows.
    #[value(name = "CsvChunker")]
    Csv,
    /// One chunk per item of a JSON list (Rust extension to the CLI; the
    /// chunker is Python's `JsonListChunker`).
    #[value(name = "JsonListChunker")]
    JsonList,
}

impl From<ChunkerArg> for cognee::cognify::ChunkStrategy {
    fn from(arg: ChunkerArg) -> Self {
        match arg {
            ChunkerArg::Text => Self::Paragraph,
            ChunkerArg::Langchain => Self::Recursive,
            ChunkerArg::Csv => Self::Csv,
            ChunkerArg::JsonList => Self::JsonList,
        }
    }
}

#[derive(Debug, Args)]
pub struct CognifyArgs {
    #[arg(long = "datasets", short = 'd')]
    pub datasets: Vec<String>,

    #[arg(long = "chunk-size")]
    pub chunk_size: Option<u32>,

    /// Ontology file(s) to ground entities in, comma-separated; overrides
    /// `ontology.file_path`. Every listed file must exist.
    #[arg(long = "ontology-file")]
    pub ontology_file: Option<String>,

    /// Chunker for this run. Overrides the configured `chunk_strategy`; when
    /// omitted, that setting applies (default: `TextChunker`).
    #[arg(long = "chunker")]
    pub chunker: Option<ChunkerArg>,

    #[arg(long = "background", short = 'b', default_value_t = false)]
    pub background: bool,

    /// Overrides `LLM_MAX_RETRIES` for this invocation.
    ///
    /// Structured-output re-asks only; every adapter floors the value at 1, so
    /// `0` means "one attempt, no re-ask". The transport ladder underneath is
    /// `LLM_NETWORK_RETRIES`, which has no flag — set the env var, or
    /// `LLM_MIN_RETRY_SECONDS=0` to shorten a ladder that would otherwise keep
    /// waiting out its time floor.
    #[arg(long = "llm-max-retries", value_parser = clap::value_parser!(u32).range(0..))]
    pub llm_max_retries: Option<u32>,

    #[arg(long = "llm-max-parallel-requests", value_parser = clap::value_parser!(u32).range(1..))]
    pub llm_max_parallel_requests: Option<u32>,

    #[command(flatten)]
    pub graph_schema: GraphSchemaArgs,

    #[command(flatten)]
    pub ontology_mode: OntologyModeArgs,

    /// Graph extractor for this run: `auto` (the LLM when one is usable, else
    /// the local GLiNER extractor), `llm`, `gliner` (alias `gliner_demo`) or
    /// another registered kind. Overrides `GRAPH_EXTRACTOR`; Python's
    /// `extractor` argument.
    #[arg(long = "extractor")]
    pub extractor: Option<String>,

    /// Tenant to run as; without `--datasets`, cognify runs on the owner's datasets
    /// in this tenant. Datasets are matched by strict tenant equality: a dataset
    /// added with `--tenant-id T` is found only with `--tenant-id T`; without the
    /// flag only tenant-less datasets are reachable.
    #[arg(long = "tenant-id")]
    pub tenant_id: Option<String>,
}

#[derive(Debug, Args)]
pub struct AddAndCognifyArgs {
    #[arg(required = true)]
    pub data: Vec<String>,

    /// Dataset name; defaults to the `default_dataset_name` setting
    /// (`COGNEE_DEFAULT_DATASET_NAME`, default `main_dataset`).
    #[arg(long = "dataset-name", short = 'd')]
    pub dataset_name: Option<String>,

    #[arg(long = "chunk-size")]
    pub chunk_size: Option<u32>,

    /// Ontology file(s) to ground entities in, comma-separated; overrides
    /// `ontology.file_path`. Every listed file must exist.
    #[arg(long = "ontology-file")]
    pub ontology_file: Option<String>,

    /// Chunker for this run. Overrides the configured `chunk_strategy`; when
    /// omitted, that setting applies (default: `TextChunker`).
    #[arg(long = "chunker")]
    pub chunker: Option<ChunkerArg>,

    /// Overrides `LLM_MAX_RETRIES` for this invocation.
    ///
    /// Structured-output re-asks only; every adapter floors the value at 1, so
    /// `0` means "one attempt, no re-ask". The transport ladder underneath is
    /// `LLM_NETWORK_RETRIES`, which has no flag — set the env var, or
    /// `LLM_MIN_RETRY_SECONDS=0` to shorten a ladder that would otherwise keep
    /// waiting out its time floor.
    #[arg(long = "llm-max-retries", value_parser = clap::value_parser!(u32).range(0..))]
    pub llm_max_retries: Option<u32>,

    #[arg(long = "llm-max-parallel-requests", value_parser = clap::value_parser!(u32).range(1..))]
    pub llm_max_parallel_requests: Option<u32>,

    /// Tenant to add and cognify as (applies to both the add and the dataset
    /// lookup). Datasets are matched by strict tenant equality: a dataset added
    /// with `--tenant-id T` is found only with `--tenant-id T`; without the flag
    /// only tenant-less datasets are reachable.
    #[arg(long = "tenant-id")]
    pub tenant_id: Option<String>,

    #[command(flatten)]
    pub graph_schema: GraphSchemaArgs,

    #[command(flatten)]
    pub ontology_mode: OntologyModeArgs,

    /// Graph extractor for this run: `auto` (the LLM when one is usable, else
    /// the local GLiNER extractor), `llm`, `gliner` (alias `gliner_demo`) or
    /// another registered kind. Overrides `GRAPH_EXTRACTOR`; Python's
    /// `extractor` argument.
    #[arg(long = "extractor")]
    pub extractor: Option<String>,
}

/// Custom graph model flags shared by `cognify` and `add-and-cognify`.
///
/// Python's CLI has neither; they expose the `graph_model` and
/// `chunk_attachment` arguments of Python's `cognify()`. Both are validated
/// (the schema compiled) before any component is built, so a bad value fails
/// with exit code 2 instead of being ignored.
#[derive(Debug, Default, Args)]
pub struct GraphSchemaArgs {
    /// JSON file holding a custom graph model's JSON Schema, extracted instead
    /// of the default KnowledgeGraph (Python's `graph_model`). `{}` means the
    /// default model. See
    /// docs/guides/custom-graph-schema.md for the schema contract.
    #[arg(
        long = "graph-schema",
        value_name = "FILE",
        conflicts_with = "graph_spec"
    )]
    pub graph_schema: Option<std::path::PathBuf>,

    /// JSON file holding a custom graph model in the spec DSL (entities,
    /// typed fields and relations; Python's `GraphSchemaSpec`), compiled into
    /// a `--graph-schema`. See docs/guides/custom-graph-schema.md.
    #[arg(long = "graph-spec", value_name = "FILE")]
    pub graph_spec: Option<std::path::PathBuf>,

    /// How each chunk links to the custom graph extracted from it: `direct`
    /// (the root, the default) or `all` (every stored node). Requires
    /// `--graph-schema` or `--graph-spec`.
    #[arg(long = "chunk-attachment", value_enum)]
    pub chunk_attachment: Option<ChunkAttachmentArg>,
}

/// `--ontology-mode`, shared by `cognify`, `add-and-cognify`, `update` and
/// `remember`. Python's CLI has no such flag; it is the per-call
/// `ontology_config["ontology_mode"]` of Python's `cognify()`.
#[derive(Debug, Default, Args)]
pub struct OntologyModeArgs {
    /// How strictly the ontology applies to this run: `annotate` enriches
    /// matched entities only; `strict` also drops every extracted entity the
    /// ontology does not ground, with its edges, and refuses an ontology that
    /// loaded nothing. Overrides the `ontology.mode` setting.
    #[arg(long = "ontology-mode", value_enum)]
    pub ontology_mode: Option<OntologyModeArg>,
}

/// `--ontology-mode` values, Python's `ONTOLOGY_MODE` spellings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OntologyModeArg {
    #[value(name = "annotate")]
    Annotate,
    #[value(name = "strict")]
    Strict,
}

impl From<OntologyModeArg> for cognee::cognify::OntologyMode {
    fn from(value: OntologyModeArg) -> Self {
        match value {
            OntologyModeArg::Annotate => Self::Annotate,
            OntologyModeArg::Strict => Self::Strict,
        }
    }
}

/// `--chunk-attachment` values, Python's `chunk_attachment` spellings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ChunkAttachmentArg {
    #[value(name = "direct")]
    Direct,
    #[value(name = "all")]
    All,
}

impl From<ChunkAttachmentArg> for cognee::cognify::ChunkAttachment {
    fn from(value: ChunkAttachmentArg) -> Self {
        match value {
            ChunkAttachmentArg::Direct => Self::Direct,
            ChunkAttachmentArg::All => Self::All,
        }
    }
}

#[derive(Debug, Clone, ValueEnum)]
pub enum QueryTypeArg {
    #[value(name = "GRAPH_COMPLETION")]
    GraphCompletion,
    #[value(name = "HYBRID_COMPLETION")]
    HybridCompletion,
    #[value(name = "RAG_COMPLETION")]
    RagCompletion,
    #[value(name = "CHUNKS")]
    Chunks,
    #[value(name = "SUMMARIES")]
    Summaries,
    #[value(name = "CODE")]
    Code,
    #[value(name = "CYPHER")]
    Cypher,
    #[value(name = "TEMPORAL")]
    Temporal,
}

#[derive(Debug, Clone, ValueEnum)]
pub enum OutputFormatArg {
    #[value(name = "json")]
    Json,
    #[value(name = "pretty")]
    Pretty,
    #[value(name = "simple")]
    Simple,
}

/// Lower the logging keys of `Settings` into the logging config.
///
/// The CLI initialises logging after loading `Settings` (defaults < config file
/// < env), so `log_level` and `logs_root_directory` set with
/// `cognee-cli config set` take effect here. Each only fills a value the
/// logging environment left unset, which keeps the documented precedence:
/// `RUST_LOG` > `LOG_LEVEL` > the config file's `log_level` > cognee's default
/// filter, and `COGNEE_LOGS_DIR` > the config file's `logs_root_directory` >
/// `~/.cognee/logs`. (`Settings` already carries `LOG_LEVEL` /
/// `COGNEE_LOGS_DIR` when they are set, so the two sources agree.)
pub fn lower_logging_settings(cfg: &mut cognee_logging::LoggingConfig, settings: &Settings) {
    if cfg.level_filter.is_none() && !settings.log_level.is_empty() {
        cfg.level_filter = Some(cognee_logging::normalize_level_filter(&settings.log_level));
    }
    if cfg.logs_dir_override.is_none() && !settings.logs_root_directory.is_empty() {
        cfg.logs_dir_override = Some(std::path::PathBuf::from(&settings.logs_root_directory));
    }
}

/// Which stream the console log layer should use for this invocation.
///
/// Any invocation whose stdout is a **contract with a program** gets stderr,
/// because the console layer writing to stdout corrupts that contract: the
/// payload ends up preceded by timestamped log lines, so `serde_json::from_str`
/// reads the `2026` of the first timestamp as a number and fails with "trailing
/// characters at line 1 column 5".
///
/// That covers more than `--output-format json`:
///
/// - `json` — the obvious one, a single JSON document.
/// - `simple` — also machine output, not prose. `search`'s `Simple` arm prints
///   `item.payload`, a `serde_json::Value`, one per line (NDJSON). This repo's
///   own cross-SDK harness consumes it programmatically and had to work around
///   the pollution with `RUST_LOG=error` plus a log-prefix-stripping regex
///   (`e2e-cross-sdk/harness/helpers.py`).
/// - `export` / `visualize` — `println!` a bare path, for `$(cognee-cli …)`.
/// - `bench` — `println!` a JSON result, with every progress line deliberately
///   on `eprintln!` already; `docs/performance/mock-benchmark.md` documents the
///   stdout contract.
///
/// `pretty` and every other command keep stdout, deliberately. This CLI routes
/// its whole human-facing surface through `tracing` — not only diagnostics but
/// progress lines like "Cognify completed." — so switching those too would
/// relocate all of it to stderr. That is a UX decision well beyond fixing a
/// broken machine contract, and ten `cli_e2e` assertions pin the
/// current placement as intended behaviour. The faithful end state is Python's
/// (`cognee/cli/logging_utils.py` puts its handler on stderr in every mode,
/// with data via `echo`), and getting there means routing CLI messages through
/// something other than `tracing` — a separate change.
///
/// Known gap: `run-sequence` parses its steps internally
/// (`commands/run_sequence.rs`), so a step's `-f json` is invisible here and
/// that invocation keeps stdout.
pub fn console_stream_for(command: &Commands) -> cognee_logging::ConsoleStream {
    use cognee_logging::ConsoleStream;
    let format = match command {
        Commands::Search(args) => &args.output_format,
        Commands::Recall(args) => &args.output_format,
        // stdout is a path or a JSON document for these, regardless of flags.
        // `Visualize` and `Bench` are feature-gated on the enum, so their arms
        // must be too — a slim CLI build has no such variants.
        Commands::Export(_) => return ConsoleStream::Stderr,
        #[cfg(feature = "visualization")]
        Commands::Visualize(_) => return ConsoleStream::Stderr,
        #[cfg(feature = "bench")]
        Commands::Bench(_) => return ConsoleStream::Stderr,
        _ => return ConsoleStream::Stdout,
    };
    match format {
        OutputFormatArg::Json | OutputFormatArg::Simple => ConsoleStream::Stderr,
        OutputFormatArg::Pretty => ConsoleStream::Stdout,
    }
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    pub query_text: String,

    #[arg(long = "query-type", short = 't', default_value = "HYBRID_COMPLETION")]
    pub query_type: QueryTypeArg,

    #[arg(long = "datasets", short = 'd')]
    pub datasets: Vec<String>,

    #[arg(long = "top-k", short = 'k', default_value_t = 10)]
    pub top_k: usize,

    /// Inline system prompt text. Takes precedence over --system-prompt-path.
    #[arg(long = "system-prompt")]
    pub system_prompt: Option<String>,

    /// Path to a file containing the system prompt. Defaults to the configured
    /// `default_system_prompt_path` when neither this nor --system-prompt is set.
    #[arg(long = "system-prompt-path")]
    pub system_prompt_path: Option<String>,

    #[arg(long = "session-id")]
    pub session_id: Option<String>,

    #[arg(long = "output-format", short = 'f', default_value = "pretty")]
    pub output_format: OutputFormatArg,

    /// Overrides `LLM_MAX_RETRIES` for this invocation.
    ///
    /// Structured-output re-asks only; every adapter floors the value at 1, so
    /// `0` means "one attempt, no re-ask". The transport ladder underneath is
    /// `LLM_NETWORK_RETRIES`, which has no flag — set the env var, or
    /// `LLM_MIN_RETRY_SECONDS=0` to shorten a ladder that would otherwise keep
    /// waiting out its time floor.
    #[arg(long = "llm-max-retries", value_parser = clap::value_parser!(u32).range(0..))]
    pub llm_max_retries: Option<u32>,

    /// Tenant to search as. Datasets are matched by strict tenant equality:
    /// data added with `--tenant-id T` is found only with `--tenant-id T`;
    /// without the flag only tenant-less data is reachable.
    #[arg(long = "tenant-id")]
    pub tenant_id: Option<String>,

    /// Graph searches only: rank the triplets in this many hops around the
    /// nearest vector-search hits instead of only the edges touching them
    /// (Python's `neighborhood_depth`). Larger values load more of the graph.
    #[arg(long = "neighborhood-depth")]
    pub neighborhood_depth: Option<std::num::NonZeroUsize>,

    /// With --neighborhood-depth: expand from at most this many hits, nearest
    /// first. All of them when unset.
    #[arg(long = "neighborhood-seed-top-k")]
    pub neighborhood_seed_top_k: Option<std::num::NonZeroUsize>,

    #[command(flatten)]
    pub code: CodeSearchArgs,
}

/// The CODE-only options of `search` and `recall` (Python's
/// `add_code_arguments`, `cognee/cli/code_search.py:78-116`). Each needs
/// `--query-type CODE`; without `--code-query` a CODE search runs `explore`
/// with the query text as seed.
#[derive(Debug, Clone, Default, Args)]
pub struct CodeSearchArgs {
    #[arg(long = "code-query", value_name = "JSON", help = crate::code_search::CODE_QUERY_HELP)]
    pub code_query: Option<String>,

    #[arg(long = "diagram", help = crate::code_search::DIAGRAM_HELP)]
    pub diagram: Option<crate::code_search::DiagramFormatArg>,

    #[arg(long = "diagram-out", value_name = "PATH", help = crate::code_search::DIAGRAM_OUT_HELP)]
    pub diagram_out: Option<std::path::PathBuf>,
}

impl CodeSearchArgs {
    /// The options as [`crate::code_search::build_code_query`] reads them.
    pub fn options(&self) -> crate::code_search::CodeOptions<'_> {
        crate::code_search::CodeOptions {
            code_query: self.code_query.as_deref(),
            diagram: self.diagram,
            diagram_out: self.diagram_out.as_deref(),
        }
    }
}

/// Arguments for `cognee-cli remember` — one-call store (add + cognify + improve).
///
/// Mirrors the Python `cognee.remember()` SDK function. Accepts inline text
/// and/or file paths (same input handling as `add`). When `--session-id` is
/// supplied the data is stored in the session cache (session memory mode)
/// instead of the permanent knowledge graph.
#[derive(Debug, Args)]
pub struct RememberArgs {
    /// Inline text and/or file paths to remember.
    #[arg(required = true)]
    pub data: Vec<String>,

    #[command(flatten)]
    pub ontology_mode: OntologyModeArgs,

    /// Dataset name; defaults to the `default_dataset_name` setting
    /// (`COGNEE_DEFAULT_DATASET_NAME`, default `main_dataset`).
    #[arg(long = "dataset-name", short = 'd')]
    pub dataset_name: Option<String>,

    /// Store in the given session cache instead of the permanent graph.
    #[arg(long = "session-id")]
    pub session_id: Option<String>,

    /// Skip the self-improvement (`improve`) pass that normally runs after
    /// cognify. By default self-improvement is ON (Python parity:
    /// `self_improvement=True`).
    #[arg(long = "no-improve", default_value_t = false)]
    pub no_improve: bool,

    /// Graph extractor for this run: `auto` (the LLM when one is usable, else
    /// the local GLiNER extractor), `llm`, `gliner` (alias `gliner_demo`) or
    /// another registered kind. Overrides `GRAPH_EXTRACTOR`; Python's
    /// `extractor` argument.
    #[arg(long = "extractor")]
    pub extractor: Option<String>,

    /// What the data is: `code` indexes each path, a local code repository,
    /// as a code graph with no LLM (Python `remember(content_type="code")`).
    /// `skills` is not supported by this SDK yet. Not with `--session-id` or
    /// `--extractor`.
    #[arg(long = "content-type")]
    pub content_type: Option<String>,

    /// With `--content-type code`: also embed the code nodes into the vector
    /// store, for the semantic and completion retrievers (Python
    /// `index_vectors=True`; needs an embedding provider, probed once before
    /// anything is written). Off by default: the code graph is built with no
    /// embedding call. Only the nodes a run rewrites are embedded: to embed a
    /// repository loaded earlier without vectors, forget it and remember it
    /// again with this flag.
    #[arg(long = "index-vectors", default_value_t = false)]
    pub index_vectors: bool,

    #[arg(long = "tenant-id")]
    pub tenant_id: Option<String>,
}

/// Arguments for `cognee-cli recall` — smart memory query with auto-routing.
///
/// Mirrors the Python `cognee.recall()` SDK function. When `--query-type` is
/// omitted the search type is auto-routed based on the query text.
#[derive(Debug, Args)]
pub struct RecallArgs {
    pub query: String,

    /// Search type to use. When omitted, recall auto-routes the search type.
    #[arg(long = "query-type", short = 't')]
    pub query_type: Option<QueryTypeArg>,

    #[arg(long = "datasets", short = 'd')]
    pub datasets: Vec<String>,

    #[arg(long = "top-k", short = 'k', default_value_t = 10)]
    pub top_k: usize,

    #[arg(long = "session-id")]
    pub session_id: Option<String>,

    #[arg(long = "output-format", short = 'f', default_value = "pretty")]
    pub output_format: OutputFormatArg,

    /// Tenant to recall as (strict tenant equality, as for `search`).
    #[arg(long = "tenant-id")]
    pub tenant_id: Option<String>,

    /// As for `search`: hops around the nearest hits that graph searches rank.
    #[arg(long = "neighborhood-depth")]
    pub neighborhood_depth: Option<std::num::NonZeroUsize>,

    /// As for `search`: at most this many hits to expand from, nearest first.
    #[arg(long = "neighborhood-seed-top-k")]
    pub neighborhood_seed_top_k: Option<std::num::NonZeroUsize>,

    /// Sources to recall from (Python's `scope`); repeat for several. One of
    /// `auto`, `graph`, `session`, `session_first`, `session_context`,
    /// `trace`, `code`, `all` (`graph_context` is a deprecated alias of
    /// `graph`; `code` is never implied by `auto` or `all`). `tools` is an
    /// accepted name that fails as not supported yet. Omitted is `auto`.
    /// `-t CODE` with a CODE option replaces it with `code`.
    #[arg(long = "scope")]
    pub scope: Vec<String>,

    /// The profile the `session_context` source renders (Python's
    /// `context_profile`): `qa` (the default) or `agent`.
    #[arg(long = "context-profile")]
    pub context_profile: Option<String>,

    /// Stamp the guidance the `session_context` source returns as used, and
    /// archive the unused agent guidance it hides (Python's
    /// `record_context_usage`). Off by default: recall is read-only. Only
    /// your own session is ever written.
    #[arg(long = "record-context-usage", default_value_t = false)]
    pub record_context_usage: bool,

    /// When the `tools` source runs (Python's `tools_trigger`): `always` (the
    /// default) or `on_empty`. Validated now; it has no effect until the
    /// `tools` source exists.
    #[arg(long = "tools-trigger", default_value = "always")]
    pub tools_trigger: cognee::search::ToolsTrigger,

    /// What the `--node-name` values are (Python's `node_type`): a graph node
    /// class name such as `Entity`. Omitted, the names are node-set tags.
    #[arg(long = "node-type")]
    pub node_type: Option<String>,

    /// Scope the graph source to these node names; repeat for several.
    #[arg(long = "node-name")]
    pub node_name: Vec<String>,

    /// Keep the graph search's context and graph in its response, and print
    /// that response after the items (under `search_response` in JSON).
    #[arg(long = "verbose", default_value_t = false)]
    pub verbose: bool,

    /// With `-t CODE`, any of these runs the code query in recall's `code`
    /// source (`--scope code`), as Python's `recall` command does.
    #[command(flatten)]
    pub code: CodeSearchArgs,
}

/// Arguments for `cognee-cli forget` — remove memory.
///
/// Mirrors the Python `cognee.forget()` SDK function. Exactly one target must
/// be selected:
///   * `--all` — delete everything the user owns.
///   * `--data-id` (+ `--dataset-name`) — delete one data item from a dataset.
///   * `--dataset-name` — delete an entire dataset.
#[derive(Debug, Args)]
pub struct ForgetArgs {
    /// Dataset to forget (or to scope a `--data-id` deletion).
    #[arg(long = "dataset-name", short = 'd')]
    pub dataset_name: Option<String>,

    /// Forget a single data item (UUID). Requires `--dataset-name`.
    #[arg(long = "data-id", conflicts_with = "all")]
    pub data_id: Option<String>,

    /// Forget everything the current owner owns.
    #[arg(long = "all", default_value_t = false)]
    pub all: bool,

    #[arg(long = "tenant-id")]
    pub tenant_id: Option<String>,
}

/// Arguments for `cognee-cli update` — replace one document, keeping its id.
///
/// The counterpart of the Python `cognee.update()` SDK function (Python has no
/// CLI verb for it). The document keeps its `data_id`: its memory is dropped,
/// the replacement is re-added pinned to the same id, and the document is
/// cognified again. `--data-id` may also be a pre-fork (legacy) id.
#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Inline text or a file path: the replacement content.
    pub data: String,

    #[command(flatten)]
    pub ontology_mode: OntologyModeArgs,

    /// The document to replace (UUID).
    #[arg(long = "data-id")]
    pub data_id: String,

    /// Dataset name; defaults to the `default_dataset_name` setting.
    #[arg(long = "dataset-name", short = 'd')]
    pub dataset_name: Option<String>,

    /// Node-set names for the replacement (repeatable).
    #[arg(long = "node-set")]
    pub node_set: Vec<String>,

    /// Graph extractor for the re-cognify run (see `remember --extractor`).
    #[arg(long = "extractor")]
    pub extractor: Option<String>,

    /// Ontology file for the re-cognify run; overrides `ontology.file_path`
    /// (as `cognify --ontology-file`).
    #[arg(long = "ontology-file")]
    pub ontology_file: Option<String>,

    #[arg(long = "tenant-id")]
    pub tenant_id: Option<String>,
}

/// Arguments for `cognee-cli improve` — enrich existing memory / bridge sessions.
///
/// Mirrors the Python `cognee.improve()` SDK function. Runs the four-stage
/// session-graph bridge: apply feedback weights, persist session Q&A to the
/// graph, distill lessons, and sync graph edges back into sessions.
#[derive(Debug, Args)]
pub struct ImproveArgs {
    /// Dataset name; defaults to the `default_dataset_name` setting
    /// (`COGNEE_DEFAULT_DATASET_NAME`, default `main_dataset`).
    #[arg(long = "dataset-name", short = 'd')]
    pub dataset_name: Option<String>,

    /// Session id(s) to bridge into the permanent graph. Repeatable.
    #[arg(long = "session-id")]
    pub session_id: Vec<String>,

    /// Learning rate of the `feedback_weights` stage, in (0, 1]. Defaults to
    /// the `improve.feedback_alpha` setting (`IMPROVE_FEEDBACK_ALPHA`, 0.1).
    #[arg(long = "feedback-alpha")]
    pub feedback_alpha: Option<f64>,

    /// Run the `global_context_index` stage: bare flag or `=true` forces it
    /// on, `=false` forces it off. Absent follows the
    /// `improve.global_context_index` setting (`IMPROVE_GLOBAL_CONTEXT_INDEX`,
    /// default on).
    #[arg(
        long = "build-global-context-index",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub build_global_context_index: Option<bool>,

    /// Run the `review_conflicts` stage: bare flag or `=true` forces it on,
    /// `=false` forces it off. Absent follows the `improve.review_conflicts`
    /// setting (`IMPROVE_REVIEW_CONFLICTS`, default on).
    #[arg(
        long = "review-conflicts",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true"
    )]
    pub review_conflicts: Option<bool>,

    /// Python's spelling of `--review-conflicts=false`.
    #[arg(
        long = "no-review-conflicts",
        hide = true,
        conflicts_with = "review_conflicts"
    )]
    pub no_review_conflicts: bool,

    /// Opt in to the `build_truth_subspace` stage (needs `--session-id`).
    #[arg(long = "build-truth-subspace")]
    pub build_truth_subspace: bool,

    #[arg(long = "tenant-id")]
    pub tenant_id: Option<String>,
}

impl ImproveArgs {
    /// Resolved `review_conflicts` override: `None` follows the setting.
    pub fn review_conflicts(&self) -> Option<bool> {
        if self.no_review_conflicts {
            Some(false)
        } else {
            self.review_conflicts
        }
    }
}

#[derive(Debug, Clone, ValueEnum)]
pub enum DeleteModeArg {
    #[value(name = "soft")]
    Soft,
    #[value(name = "hard")]
    Hard,
}

#[derive(Debug, Args)]
pub struct DeleteArgs {
    #[arg(long = "dataset-name", short = 'd', conflicts_with = "dataset_id")]
    pub dataset_name: Option<String>,

    /// Target a dataset by UUID instead of by name. Mutually exclusive with
    /// `--dataset-name`.
    #[arg(long = "dataset-id", conflicts_with = "dataset_name")]
    pub dataset_id: Option<String>,

    /// The acting user (default: the `default_user_id` setting). With a target
    /// (`--all`, `--data-id`, `--dataset-name`/`--dataset-id`) it only names
    /// who deletes; alone it selects that user's datasets in `--tenant-id`.
    #[arg(long = "user-id", short = 'u')]
    pub user_id: Option<String>,

    /// Delete one data item. Name its dataset with `--dataset-name` or
    /// `--dataset-id` (required under `--enforce-acl`); without one, the item
    /// is detached from every dataset the acting user owns in `--tenant-id`.
    #[arg(long = "data-id")]
    pub data_id: Option<String>,

    /// Delete the acting user's datasets in `--tenant-id` (Python
    /// `datasets.delete_all`) — not a store-wide wipe. Under `--enforce-acl`:
    /// every dataset the acting user may delete in the tenant.
    #[arg(long = "all", default_value_t = false)]
    pub all: bool,

    #[arg(long = "mode", default_value = "soft")]
    pub mode: DeleteModeArg,

    #[arg(long = "dry-run", default_value_t = false)]
    pub dry_run: bool,

    #[arg(long = "force", short = 'f', default_value_t = false)]
    pub force: bool,

    /// Auto-delete the owning dataset if it becomes empty after data removal.
    /// Only applies with --data-id.
    #[arg(long = "delete-dataset-if-empty", default_value_t = false)]
    pub delete_dataset_if_empty: bool,

    /// Enforce ACL permission checks before deletion.
    ///
    /// When enabled, the acting user (--user-id) must hold "delete"
    /// permission, in --tenant-id, on each target dataset; a dataset of
    /// another user is then reachable by --dataset-id. Not available in the
    /// OSS build (no ACL backend); the cloud CLI provides it.
    #[arg(long = "enforce-acl", default_value_t = false)]
    pub enforce_acl: bool,

    /// Tenant to delete in: names and the `--user-id`/`--all` scopes resolve only
    /// in this tenant. Datasets are matched by strict tenant equality: a dataset
    /// added with `--tenant-id T` is found only with `--tenant-id T`; without the
    /// flag only tenant-less datasets are reachable.
    #[arg(long = "tenant-id")]
    pub tenant_id: Option<String>,
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub action: ConfigAction,
}

#[derive(Debug, Subcommand)]
pub enum ConfigAction {
    Get(ConfigGetArgs),
    Set(ConfigSetArgs),
    List,
    Unset(ConfigUnsetArgs),
    Reset(ConfigResetArgs),
}

#[derive(Debug, Args)]
pub struct ConfigGetArgs {
    pub key: Option<String>,
}

#[derive(Debug, Args)]
pub struct ConfigSetArgs {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Args)]
pub struct ConfigUnsetArgs {
    pub key: String,

    #[arg(long = "force", short = 'f', default_value_t = false)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct ConfigResetArgs {
    #[arg(long = "force", short = 'f', default_value_t = false)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct RunSequenceArgs {
    /// Path(s) to JSON file(s) containing the command sequence
    #[arg(required = true)]
    pub sequence_files: Vec<String>,
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are acceptable failures"
)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> Cli {
        Cli::try_parse_from(argv).expect("argv should parse")
    }

    /// `--ontology-mode` parses on every command that cognifies (SDK-1064 O6).
    #[test]
    fn ontology_mode_flag_parses_on_every_cognifying_command() {
        let data_id = "6f1c2f8e-6a59-4a39-9f0e-3c1d6c1b2a10";
        let mode = |argv: &[&str]| match parse(argv).command {
            Commands::Cognify(args) => args.ontology_mode.ontology_mode,
            Commands::AddAndCognify(args) => args.ontology_mode.ontology_mode,
            Commands::Update(args) => args.ontology_mode.ontology_mode,
            Commands::Remember(args) => args.ontology_mode.ontology_mode,
            other => panic!("not a cognifying command: {other:?}"),
        };
        let commands: [&[&str]; 4] = [
            &["cognify"],
            &["add-and-cognify", "x"],
            &["update", "x", "--data-id", data_id],
            &["remember", "x"],
        ];
        for command in commands {
            let mut argv = vec!["cognee-cli"];
            argv.extend_from_slice(command);
            assert_eq!(mode(&argv), None, "{command:?} without the flag");
            argv.extend_from_slice(&["--ontology-mode", "strict"]);
            assert_eq!(
                mode(&argv),
                Some(OntologyModeArg::Strict),
                "{command:?} --ontology-mode strict"
            );
            let last = argv.len() - 1;
            argv[last] = "annotate";
            assert_eq!(
                mode(&argv),
                Some(OntologyModeArg::Annotate),
                "{command:?} --ontology-mode annotate"
            );
        }
    }

    /// `--no-telemetry` is global: accepted before or after the subcommand.
    #[test]
    fn no_telemetry_flag_is_global() {
        assert!(!parse(&["cognee-cli", "search", "q"]).no_telemetry);
        assert!(parse(&["cognee-cli", "--no-telemetry", "search", "q"]).no_telemetry);
        assert!(parse(&["cognee-cli", "search", "q", "--no-telemetry"]).no_telemetry);
    }

    /// SDK-1206: the stage flags are tri-state: absent follows the setting,
    /// a bare flag or `=true` forces on, `=false` forces off.
    #[test]
    fn improve_stage_flags_are_tri_state() {
        let flags = |extra: &[&str]| {
            let mut argv = vec!["cognee-cli", "improve"];
            argv.extend_from_slice(extra);
            match parse(&argv).command {
                Commands::Improve(args) => (args.build_global_context_index, args.review_conflicts),
                other => panic!("not improve: {other:?}"),
            }
        };
        assert_eq!(flags(&[]), (None, None));
        let resolved = |extra: &[&str]| {
            let mut argv = vec!["cognee-cli", "improve"];
            argv.extend_from_slice(extra);
            match parse(&argv).command {
                Commands::Improve(a) => a.review_conflicts(),
                other => panic!("not improve: {other:?}"),
            }
        };
        assert_eq!(resolved(&[]), None);
        assert_eq!(resolved(&["--review-conflicts"]), Some(true));
        assert_eq!(resolved(&["--review-conflicts=false"]), Some(false));
        assert_eq!(resolved(&["--no-review-conflicts"]), Some(false));
        assert!(
            Cli::try_parse_from([
                "cognee-cli",
                "improve",
                "--no-review-conflicts",
                "--review-conflicts"
            ])
            .is_err()
        );
        assert_eq!(
            flags(&["--build-global-context-index", "--review-conflicts"]),
            (Some(true), Some(true))
        );
        assert_eq!(
            flags(&[
                "--build-global-context-index=false",
                "--review-conflicts=false"
            ]),
            (Some(false), Some(false))
        );
    }

    /// `TRIPLET_COMPLETION` was removed (SDK-1039): `search` and `recall`
    /// reject it as an unknown `--query-type` value.
    #[test]
    fn triplet_completion_is_an_unknown_query_type() {
        for cmd in ["search", "recall"] {
            let err = Cli::try_parse_from(["cognee-cli", cmd, "q", "-t", "TRIPLET_COMPLETION"])
                .expect_err("TRIPLET_COMPLETION must not parse");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::InvalidValue,
                "{cmd}: {err}"
            );
        }
    }

    /// The public `memify` command was removed (SDK-1039, Python SDK-1115), and
    /// `improve` no longer takes the node-name scope that only fed memify.
    #[test]
    fn memify_command_and_improve_node_name_are_removed() {
        let err = Cli::try_parse_from(["cognee-cli", "memify"])
            .expect_err("memify must not parse as a subcommand");
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidSubcommand);
        let err = Cli::try_parse_from(["cognee-cli", "improve", "--node-name", "Alice"])
            .expect_err("improve --node-name must not parse");
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    /// Config-file logging keys fill only what the logging env left unset.
    #[test]
    fn lower_logging_settings_fills_only_unset_values() {
        let settings = Settings {
            log_level: "debug".into(),
            logs_root_directory: "/from/config".into(),
            ..Settings::default()
        };

        let mut cfg = cognee_logging::LoggingConfig::defaults();
        lower_logging_settings(&mut cfg, &settings);
        assert_eq!(cfg.level_filter.as_deref(), Some("debug"));
        assert_eq!(
            cfg.logs_dir_override.as_deref(),
            Some(std::path::Path::new("/from/config"))
        );

        let mut cfg = cognee_logging::LoggingConfig::defaults();
        cfg.level_filter = Some("trace".into()); // RUST_LOG
        cfg.logs_dir_override = Some("/from/env".into());
        lower_logging_settings(&mut cfg, &settings);
        assert_eq!(cfg.level_filter.as_deref(), Some("trace"));
        assert_eq!(
            cfg.logs_dir_override.as_deref(),
            Some(std::path::Path::new("/from/env"))
        );

        // Empty settings (the defaults) leave the logging defaults alone.
        let mut cfg = cognee_logging::LoggingConfig::defaults();
        lower_logging_settings(&mut cfg, &Settings::default());
        assert_eq!(cfg.level_filter, None);
        assert_eq!(cfg.logs_dir_override, None);
    }

    /// The SDK-1040 recall flags parse, with Python's defaults when omitted
    /// (`scope` auto, `tools_trigger="always"`, no node scope, not verbose).
    #[test]
    fn recall_accepts_the_sdk_1040_flags() {
        use cognee::search::ToolsTrigger;
        match parse(&[
            "cognee-cli",
            "recall",
            "q",
            "--scope",
            "session_first",
            "--scope",
            "session_context",
            "--context-profile",
            "agent",
            "--tools-trigger",
            "on_empty",
            "--node-type",
            "Entity",
            "--node-name",
            "Alice",
            "--node-name",
            "Bob",
            "--verbose",
            "--record-context-usage",
        ])
        .command
        {
            Commands::Recall(args) => {
                assert_eq!(args.scope, ["session_first", "session_context"]);
                assert_eq!(args.context_profile.as_deref(), Some("agent"));
                assert!(args.record_context_usage);
                assert_eq!(args.tools_trigger, ToolsTrigger::OnEmpty);
                assert_eq!(args.node_type.as_deref(), Some("Entity"));
                assert_eq!(args.node_name, ["Alice", "Bob"]);
                assert!(args.verbose);
            }
            other => panic!("expected recall, got {other:?}"),
        }
        match parse(&["cognee-cli", "recall", "q"]).command {
            Commands::Recall(args) => {
                assert!(args.scope.is_empty());
                assert_eq!(args.context_profile, None);
                assert!(!args.record_context_usage);
                assert_eq!(args.tools_trigger, ToolsTrigger::Always);
                assert_eq!(args.node_type, None);
                assert!(args.node_name.is_empty());
                assert!(!args.verbose);
            }
            other => panic!("expected recall, got {other:?}"),
        }
    }

    /// An unknown `--tools-trigger` is refused at parse time with Python's
    /// message (`recall.py:596-600`).
    #[test]
    fn recall_rejects_an_unknown_tools_trigger() {
        let error = Cli::try_parse_from(["cognee-cli", "recall", "q", "--tools-trigger", "never"])
            .expect_err("an unknown tools trigger must not parse")
            .to_string();
        assert!(
            error.contains("Invalid tools_trigger 'never'. Valid values: 'always', 'on_empty'."),
            "unexpected error: {error}"
        );
    }

    /// `--tenant-id` reaches every dataset command — `search`, `recall`,
    /// `cognify`, `add-and-cognify`, `delete` —
    /// (symmetric with `add` / `remember` / `improve`), so CLI-written tenanted
    /// data stays reachable under strict tenant matching.
    #[test]
    fn tenant_id_is_accepted_by_every_dataset_command() {
        let t = "6f1c2f8e-6a59-4a39-9f0e-3c1d6c1b2a10";
        match parse(&["cognee-cli", "search", "q", "--tenant-id", t]).command {
            Commands::Search(args) => assert_eq!(args.tenant_id.as_deref(), Some(t)),
            other => panic!("expected search, got {other:?}"),
        }
        match parse(&["cognee-cli", "recall", "q", "--tenant-id", t]).command {
            Commands::Recall(args) => assert_eq!(args.tenant_id.as_deref(), Some(t)),
            other => panic!("expected recall, got {other:?}"),
        }
        match parse(&["cognee-cli", "search", "q"]).command {
            Commands::Search(args) => assert_eq!(args.tenant_id, None),
            other => panic!("expected search, got {other:?}"),
        }
        match parse(&["cognee-cli", "cognify", "--tenant-id", t]).command {
            Commands::Cognify(args) => assert_eq!(args.tenant_id.as_deref(), Some(t)),
            other => panic!("expected cognify, got {other:?}"),
        }
        match parse(&["cognee-cli", "add-and-cognify", "x", "--tenant-id", t]).command {
            Commands::AddAndCognify(args) => assert_eq!(args.tenant_id.as_deref(), Some(t)),
            other => panic!("expected add-and-cognify, got {other:?}"),
        }
        match parse(&["cognee-cli", "delete", "--all", "--tenant-id", t]).command {
            Commands::Delete(args) => assert_eq!(args.tenant_id.as_deref(), Some(t)),
            other => panic!("expected delete, got {other:?}"),
        }
        match parse(&["cognee-cli", "cognify"]).command {
            Commands::Cognify(args) => assert_eq!(args.tenant_id, None),
            other => panic!("expected cognify, got {other:?}"),
        }
        assert_eq!(
            crate::commands::parse_tenant_id(Some(t)).unwrap(),
            Some(uuid::Uuid::parse_str(t).unwrap())
        );
        assert_eq!(crate::commands::parse_tenant_id(None).unwrap(), None);
        assert!(crate::commands::parse_tenant_id(Some("not-a-uuid")).is_err());
    }

    /// The regression this guards: the flag parsed fine before SDK-511 and was
    /// then dropped on the floor, so a parse-only assertion would have passed
    /// against the bug. These assert the value is *reachable* from `Commands`,
    /// which is what `run()` folds into `Settings`.
    #[test]
    fn llm_max_retries_is_reachable_from_every_subcommand_that_declares_it() {
        for argv in [
            vec!["cognee-cli", "cognify", "--llm-max-retries", "10"],
            vec![
                "cognee-cli",
                "add-and-cognify",
                "--llm-max-retries",
                "10",
                "data.txt",
            ],
            vec!["cognee-cli", "search", "--llm-max-retries", "10", "q"],
        ] {
            let cli = parse(&argv);
            assert_eq!(
                cli.command.llm_max_retries_override(),
                Some(10),
                "flag was not reachable from {:?}",
                argv[1],
            );
        }
    }

    #[test]
    fn absent_flag_yields_no_override_so_config_and_env_still_win() {
        let cli = parse(&["cognee-cli", "cognify"]);
        assert_eq!(cli.command.llm_max_retries_override(), None);
    }

    #[test]
    fn subcommand_without_the_flag_yields_no_override() {
        let cli = parse(&["cognee-cli", "add", "data.txt"]);
        assert_eq!(cli.command.llm_max_retries_override(), None);
    }

    /// `LLM_MAX_RETRIES=0` parses and is stored, so the flag accepting it keeps
    /// the two surfaces consistent. What `0` then *means* is provider-dependent
    /// — see the flag's doc comment — so this asserts only that it survives
    /// parsing rather than asserting an equivalence that does not hold.
    #[test]
    fn zero_is_accepted_to_match_the_env_var() {
        let cli = parse(&["cognee-cli", "cognify", "--llm-max-retries", "0"]);
        assert_eq!(cli.command.llm_max_retries_override(), Some(0));
    }

    /// A `run-sequence` step is parsed by `run_sequence::run`, not `main::run`,
    /// so it needs its own fold. This pins the half of the contract that lives
    /// here: a step command parsed out of a sequence file still exposes its
    /// override. `demo/sequences/demo_pipeline.json` passes this flag.
    #[test]
    fn a_sequence_step_command_still_exposes_its_override() {
        // Copied from `demo/sequences/demo_pipeline.json`, shaped as
        // `run_sequence::run` builds it: argv0 + the step's own command array.
        let cli = parse(&[
            "cognee-cli",
            "cognify",
            "--datasets",
            "demo",
            "--chunk-size",
            "700",
            "--llm-max-retries",
            "3",
            "--llm-max-parallel-requests",
            "4",
        ]);
        assert_eq!(cli.command.llm_max_retries_override(), Some(3));
    }

    #[test]
    fn apply_overrides_writes_the_flag_into_settings() {
        let cli = parse(&["cognee-cli", "cognify", "--llm-max-retries", "10"]);
        let mut settings = Settings::default();
        assert_ne!(
            settings.llm().max_retries,
            10,
            "default must differ from the test value"
        );

        cli.command.apply_overrides(&mut settings);

        assert_eq!(settings.llm().max_retries, 10);
    }

    #[test]
    fn apply_overrides_leaves_settings_alone_when_the_flag_is_absent() {
        let cli = parse(&["cognee-cli", "cognify"]);
        // 7 stands in for a value that came from config.json or the env.
        let mut settings = Settings::default();
        settings
            .sections
            .insert("llm.max_retries".to_string(), serde_json::json!(7));

        cli.command.apply_overrides(&mut settings);

        assert_eq!(
            settings.llm().max_retries,
            7,
            "an absent flag must not clobber config or env",
        );
    }
}

#[cfg(test)]
mod console_stream_tests {
    use super::*;
    use clap::Parser;
    use cognee_logging::ConsoleStream;

    fn stream_for(args: &[&str]) -> ConsoleStream {
        match Cli::try_parse_from(args) {
            Ok(cli) => console_stream_for(&cli.command),
            Err(e) => panic!("fixture args {args:?} must parse: {e}"),
        }
    }

    #[test]
    fn machine_readable_output_moves_console_logs_off_stdout() {
        for args in [
            // json: a single JSON document.
            vec!["cognee-cli", "search", "q", "--output-format", "json"],
            // Short flag and `=` form are clap's problem, not ours — assert
            // they reach the same decision so the spelling cannot drift.
            vec!["cognee-cli", "search", "q", "-f", "json"],
            vec!["cognee-cli", "recall", "q", "--output-format=json"],
            // simple: NDJSON, not prose — `Simple` prints `item.payload`,
            // which is a `serde_json::Value`. The cross-SDK harness parses it.
            vec!["cognee-cli", "search", "q", "--output-format", "simple"],
            vec!["cognee-cli", "recall", "q", "-f", "simple"],
            // These `println!` a bare path or a JSON document regardless of
            // flags, so their stdout is a contract too. `visualize`/`bench` are
            // feature-gated subcommands; only assert what this build has.
            vec!["cognee-cli", "export", "-o", "out"],
            #[cfg(feature = "visualization")]
            vec!["cognee-cli", "visualize"],
        ] {
            assert_eq!(
                stream_for(&args),
                ConsoleStream::Stderr,
                "expected stderr for {args:?}"
            );
        }
    }

    #[test]
    fn human_output_and_other_commands_keep_stdout() {
        // Not a fallback. The CLI routes progress lines like "Cognify
        // completed." through tracing too, and ten cli_e2e
        // assertions pin those on stdout. Moving them is a UX change, not part
        // of fixing a broken machine contract.
        for args in [
            vec!["cognee-cli", "search", "q"],
            vec!["cognee-cli", "search", "q", "--output-format", "pretty"],
            vec!["cognee-cli", "recall", "q", "-f", "pretty"],
            vec!["cognee-cli", "cognify", "--datasets", "d"],
            vec!["cognee-cli", "config", "get", "default_user_id"],
        ] {
            assert_eq!(
                stream_for(&args),
                ConsoleStream::Stdout,
                "expected stdout for {args:?}"
            );
        }
    }
}
