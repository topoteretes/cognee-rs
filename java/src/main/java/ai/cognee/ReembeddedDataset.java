package ai.cognee;

import com.fasterxml.jackson.databind.JsonNode;
import java.util.ArrayList;
import java.util.List;

/**
 * Result of {@link CogneeDatasets#reembed}: what a re-embed left the dataset with (Python's
 * {@code ReembeddedDataset}). Underlying keys are snake_case.
 */
public final class ReembeddedDataset {
    private final JsonNode root;

    ReembeddedDataset(JsonNode root) {
        this.root = root;
    }

    public JsonNode raw() {
        return root;
    }

    /** The model the dataset is now recorded as embedded with. */
    public String embeddingModel() { return root.path("embedding_model").asText(); }

    /** That model's width. */
    public int embeddingDimensions() { return root.path("embedding_dimensions").asInt(); }

    /** The collections whose vectors were computed again. */
    public List<String> collections() {
        List<String> out = new ArrayList<>();
        root.path("collections").forEach(n -> out.add(n.asText()));
        return out;
    }

    /** Rows this call embedded: fewer when it continued an earlier call. */
    public int rowsEmbedded() { return root.path("rows_embedded").asInt(); }
}
