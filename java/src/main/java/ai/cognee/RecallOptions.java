package ai.cognee;

import java.util.List;
import java.util.Map;

/** Per-call options for {@link Cognee#recall}. */
public final class RecallOptions extends Options {
    public RecallOptions searchType(SearchType t) { if (t != null) put("searchType", t.wire()); return this; }
    public RecallOptions datasets(List<String> d) { put("datasets", d); return this; }
    /**
     * Dataset UUIDs to restrict graph search to. Takes precedence over
     * {@link #datasets}; an empty list is no filter. Every entry must be a
     * valid UUID — a malformed one is rejected rather than dropped, so a typo
     * cannot silently widen the query.
     */
    public RecallOptions datasetIds(List<String> ids) { put("datasetIds", ids); return this; }
    /**
     * Tenant UUID, matching the {@code tenant} passed to {@code add}/{@code cognify}.
     * Scopes {@link #datasets} name resolution: one handle can hold same-named
     * datasets in several tenants. Omit for the single-tenant default.
     */
    public RecallOptions tenant(String tenant) { put("tenant", tenant); return this; }
    public RecallOptions topK(int n) { put("topK", n); return this; }
    public RecallOptions autoRoute(boolean b) { put("autoRoute", b); return this; }
    public RecallOptions sessionId(String s) { put("sessionId", s); return this; }
    /**
     * A single scope: "auto", "graph", "session", "session_first",
     * "session_context", "trace", "code" or "all" ("graph_context" is a
     * deprecated alias of "graph"). "code" runs the deterministic code-graph
     * source (see {@link #codeQuery}) and is never implied by "auto" or
     * "all". "tools" is an accepted name that fails validation as not
     * supported yet.
     */
    public RecallOptions scope(String scope) { put("scope", scope); return this; }
    /** Multiple scopes, e.g. ["graph","session"]. */
    public RecallOptions scope(List<String> scopes) { put("scope", scopes); return this; }
    /** As {@link SearchOptions#neighborhoodDepth}. */
    public RecallOptions neighborhoodDepth(int n) { put("neighborhoodDepth", n); return this; }
    /** As {@link SearchOptions#neighborhoodSeedTopK}. */
    public RecallOptions neighborhoodSeedTopK(int n) { put("neighborhoodSeedTopK", n); return this; }
    /** As {@link SearchOptions#includeReferences}; evidence lands in each result's {@code metadata.evidence}. */
    public RecallOptions includeReferences(boolean enabled) { put("includeReferences", enabled); return this; }
    /**
     * The profile the "session_context" scope renders: "qa" (default) or
     * "agent". Not validated: an unknown profile matches no entries.
     */
    public RecallOptions contextProfile(String profile) { put("contextProfile", profile); return this; }
    /**
     * Stamp the guidance the "session_context" scope returns as used, and
     * archive the unused agent guidance it hides. Default false: recall is
     * read-only. Only the caller's own session is written.
     */
    public RecallOptions recordContextUsage(boolean enabled) { put("recordContextUsage", enabled); return this; }
    /**
     * When the "tools" scope runs: "always" (default) or "on_empty". Validated
     * on every call; no effect until that scope exists.
     */
    public RecallOptions toolsTrigger(String trigger) { put("toolsTrigger", trigger); return this; }
    /** What the {@link #nodeName} values are: a graph node class such as "Entity". Omitted, they are node-set tags. */
    public RecallOptions nodeType(String t) { put("nodeType", t); return this; }
    /** Scope the graph source to these node names. */
    public RecallOptions nodeName(List<String> n) { put("nodeName", n); return this; }
    /** How {@link #nodeName} combines: "OR" (default) or "AND". */
    public RecallOptions nodeNameFilterOperator(String op) { put("nodeNameFilterOperator", op); return this; }
    /** Keep the graph search's context and graph in its response. */
    public RecallOptions verbose(boolean b) { put("verbose", b); return this; }
    /**
     * As {@link SearchOptions#llmConfig}: the whole recall runs with this LLM,
     * routing included (an LLM without a key answers completion types with
     * context only).
     */
    public RecallOptions llmConfig(Map<String, Object> c) { put("llmConfig", c); return this; }
    /** As {@link SearchOptions#embeddingConfig}. */
    public RecallOptions embeddingConfig(Map<String, Object> c) { put("embeddingConfig", c); return this; }
    /**
     * The operation the "code" scope runs, as {@link SearchOptions#codeQuery}
     * (Python's {@code code_query}), e.g.
     * {@code {"operation": "impact_analysis", "name": "UserService"}}. Without
     * it the scope runs {@code explore} with the query text as seed. Only
     * valid when the scope includes "code" (a validation error otherwise).
     * Its facts are items with source "code"; a seed the code graph cannot
     * resolve contributes nothing.
     *
     * @param q the operation and its snake_case arguments
     */
    public RecallOptions codeQuery(Map<String, Object> q) { put("codeQuery", q); return this; }
}
