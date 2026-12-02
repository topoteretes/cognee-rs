package ai.cognee;

import com.fasterxml.jackson.annotation.JsonIgnoreProperties;
import com.fasterxml.jackson.annotation.JsonProperty;
import com.fasterxml.jackson.databind.JsonNode;
import java.util.List;

/**
 * The memify run a completed pipeline-backed {@link Cognee#improve} stage reports in {@link
 * ImproveStageResult#run()}: Python's {@code StageResult.run} (a {@code PipelineRunCompleted}),
 * the shape HTTP {@code /improve} returns, with camelCase keys. {@code feedback_weights}, {@code
 * persist_session_qa}, {@code persist_agent_traces} and {@code global_context_index} set it when
 * they complete on an existing dataset; {@link #pipelineRunId()} names the stage's {@code
 * memify_pipeline} rows in {@code pipeline_runs}.
 *
 * <p>{@link #status()} is always {@code PipelineRunCompleted} and {@link #dataIds()} is empty.
 * {@link #dataIngestionInfo()} holds one entry whose {@link Entry#runInfo()} is the same run (a
 * {@link RunInfo}, which has no {@code dataIds}) and whose {@link Entry#dataId()} is {@code null}.
 *
 * @param status always {@code PipelineRunCompleted}
 * @param pipelineRunId the run's id, naming the stage's {@code memify_pipeline} rows
 * @param datasetId the improved dataset's id
 * @param datasetName the improved dataset's name
 * @param payload always a JSON null, which Jackson binds to a {@link JsonNode}-typed component as
 *     {@link com.fasterxml.jackson.databind.node.NullNode} ({@code payload().isNull()} is {@code
 *     true}), not as a Java {@code null}
 * @param dataIngestionInfo one entry
 * @param dataIds always empty
 */
@JsonIgnoreProperties(ignoreUnknown = true)
public record ImproveStageRun(
        @JsonProperty("status") String status,
        @JsonProperty("pipelineRunId") String pipelineRunId,
        @JsonProperty("datasetId") String datasetId,
        @JsonProperty("datasetName") String datasetName,
        @JsonProperty("payload") JsonNode payload,
        @JsonProperty("dataIngestionInfo") List<Entry> dataIngestionInfo,
        @JsonProperty("dataIds") List<String> dataIds) {

    /**
     * One per-item entry of {@link #dataIngestionInfo()}.
     *
     * @param runInfo the same run, without {@code dataIds}
     * @param dataId always {@code null}: a memify run covers no {@code Data} row
     */
    @JsonIgnoreProperties(ignoreUnknown = true)
    public record Entry(
            @JsonProperty("runInfo") RunInfo runInfo,
            @JsonProperty("dataId") String dataId) {}

    /**
     * The {@link Entry#runInfo()} of an entry: the enclosing run's status, id, dataset and
     * payload. Python nests the run with no {@code dataIds} and a {@code null} {@code
     * dataIngestionInfo}, so this record has neither component.
     *
     * @param status always {@code PipelineRunCompleted}
     * @param pipelineRunId the enclosing run's id
     * @param datasetId the improved dataset's id
     * @param datasetName the improved dataset's name
     * @param payload as {@link ImproveStageRun#payload()}: a {@link
     *     com.fasterxml.jackson.databind.node.NullNode}
     */
    @JsonIgnoreProperties(ignoreUnknown = true)
    public record RunInfo(
            @JsonProperty("status") String status,
            @JsonProperty("pipelineRunId") String pipelineRunId,
            @JsonProperty("datasetId") String datasetId,
            @JsonProperty("datasetName") String datasetName,
            @JsonProperty("payload") JsonNode payload) {}
}
