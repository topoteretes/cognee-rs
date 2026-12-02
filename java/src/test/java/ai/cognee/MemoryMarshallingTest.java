package ai.cognee;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import ai.cognee.internal.Json;
import com.fasterxml.jackson.databind.JsonNode;
import org.junit.jupiter.api.Test;

class MemoryMarshallingTest {
    @Test
    void memoryEntryQaSerializes() {
        MemoryEntry e = MemoryEntry.qa("q?", "a.").context("ctx").feedbackScore(3);
        JsonNode n = Json.tree(Json.toJson(e));
        assertEquals("qa", n.path("type").asText());
        assertEquals("q?", n.path("question").asText());
        assertEquals(3, n.path("feedbackScore").asInt());
    }

    @Test
    void improveResultDeserializes() {
        String canned = "{\"datasetId\":null,\"datasetName\":\"ds\",\"sessionIds\":[\"s1\"],"
                + "\"stages\":[{\"stage\":\"feedback_weights\",\"status\":\"completed\","
                + "\"reason\":null,\"error\":null,\"counts\":{\"sessions\":1},\"durationMs\":3}],"
                + "\"background\":false,\"finished\":true,\"error\":null,\"status\":\"completed\"}";
        ImproveResult r = Json.fromJson(canned, ImproveResult.class);
        assertEquals("ds", r.datasetName());
        assertEquals("completed", r.status());
        assertEquals("feedback_weights", r.stages().get(0).stage());
        assertEquals(1L, r.stages().get(0).counts().get("sessions"));
        // A result without the key reads as no run.
        assertNull(r.stages().get(0).run());
    }

    @Test
    void improveStageRunDeserializes() {
        String run = "{\"status\":\"PipelineRunCompleted\",\"pipelineRunId\":\"r1\","
                + "\"datasetId\":\"d1\",\"datasetName\":\"ds\",\"payload\":null";
        String canned = "{\"datasetId\":\"d1\",\"datasetName\":\"ds\",\"sessionIds\":[],"
                + "\"stages\":[{\"stage\":\"feedback_weights\",\"status\":\"skipped\","
                + "\"reason\":\"no_session_ids\",\"error\":null,\"counts\":{},\"durationMs\":0,"
                + "\"run\":null},{\"stage\":\"global_context_index\",\"status\":\"completed\","
                + "\"reason\":null,\"error\":null,\"counts\":{\"nodes_written\":0},"
                + "\"durationMs\":4,\"run\":" + run + ",\"dataIngestionInfo\":[{\"runInfo\":"
                + run + ",\"dataIngestionInfo\":null},\"dataId\":null}],\"dataIds\":[]}}],"
                + "\"background\":false,\"finished\":true,\"error\":null,\"status\":\"completed\"}";
        ImproveResult r = Json.fromJson(canned, ImproveResult.class);
        assertNull(r.stages().get(0).run());
        ImproveStageRun stageRun = r.stages().get(1).run();
        assertNotNull(stageRun);
        assertEquals("PipelineRunCompleted", stageRun.status());
        assertEquals("r1", stageRun.pipelineRunId());
        assertEquals("d1", stageRun.datasetId());
        assertEquals("ds", stageRun.datasetName());
        // JSON null binds to a JsonNode component as NullNode, not Java null.
        assertNotNull(stageRun.payload());
        assertTrue(stageRun.payload().isNull());
        assertTrue(stageRun.dataIds().isEmpty());
        assertEquals(1, stageRun.dataIngestionInfo().size());
        ImproveStageRun.Entry entry = stageRun.dataIngestionInfo().get(0);
        assertNull(entry.dataId());
        ImproveStageRun.RunInfo info = entry.runInfo();
        assertEquals("PipelineRunCompleted", info.status());
        assertEquals("r1", info.pipelineRunId());
        assertEquals("d1", info.datasetId());
        assertEquals("ds", info.datasetName());
        assertTrue(info.payload().isNull());
    }

    @Test
    void improveOptionsRequiresDatasetName() {
        // Happy path: a supplied datasetName serializes.
        JsonNode n = Json.tree(new ImproveOptions("ds").feedbackAlpha(0.2).toJson());
        assertEquals("ds", n.path("datasetName").asText());
        JsonNode flags = Json.tree(new ImproveOptions("ds")
                .buildGlobalContextIndex(true).buildTruthSubspace(true).runInBackground(true).toJson());
        assertEquals(true, flags.path("buildGlobalContextIndex").asBoolean());
        assertEquals(true, flags.path("buildTruthSubspace").asBoolean());
        assertEquals(true, flags.path("runInBackground").asBoolean());
        // datasetName is required — a null/empty name is rejected fast at the API
        // boundary (clearer than a surprising later core-side VALIDATION_ERROR).
        assertThrows(IllegalArgumentException.class, () -> new ImproveOptions(null));
        assertThrows(IllegalArgumentException.class, () -> new ImproveOptions(""));
    }

    @Test
    void waitForBackgroundTasksMarshals() {
        JsonNode n = Json.tree(new WaitForBackgroundTasksOptions().timeoutSeconds(1.5).toJson());
        assertEquals(1.5, n.path("timeoutSeconds").asDouble());
        assertEquals("null", Options.jsonOf(null));
        BackgroundTasksResult r =
                Json.fromJson("{\"finished\":false,\"pending\":2}", BackgroundTasksResult.class);
        assertEquals(false, r.finished());
        assertEquals(2L, r.pending());
    }
}
