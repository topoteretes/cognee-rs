package ai.cognee;

/** Per-call options for dataset data deletion. */
public final class DeleteDataOptions extends Options {
    /**
     * Soft or hard delete. Unset means soft, as Python's {@code delete_data};
     * {@code false} requests a hard delete, which also sweeps degree-one
     * entity nodes no ledger row names.
     */
    public DeleteDataOptions softDelete(boolean b) { put("softDelete", b); return this; }
    public DeleteDataOptions deleteDatasetIfEmpty(boolean b) { put("deleteDatasetIfEmpty", b); return this; }
}
