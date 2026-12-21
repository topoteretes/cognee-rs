package ai.cognee;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertInstanceOf;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.nio.file.Path;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletionException;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

class DatasetsTest {
    @Test
    void addThenListIsDeterministic(@TempDir Path dir) {
        try (Cognee cognee = new Cognee(TestConfig.underTempDir(dir))) {
            cognee.add(List.of(DataInput.text("x")), "ds").join();
            List<CogneeDataset> ds = cognee.datasets().list().join();
            CogneeDataset d = ds.stream()
                    .filter(x -> "ds".equals(x.name())).findFirst().orElseThrow();
            // Dataset id is uuid5(NAMESPACE_OID, "ds" + defaultOwnerId + "None") where the
            // default owner id is uuid5(NAMESPACE_OID, "default_user@example.com"). This is
            // content-addressed, so it is byte-for-byte stable across runs and SDKs.
            assertEquals("7bc453ac-8dae-5d5d-8fde-9e9f69a874ce", d.id());
            assertEquals(Boolean.TRUE, cognee.datasets().has(d.id()).join());
        }
    }

    /** Adds one item and returns the dataset's id. */
    private static String addDataset(Cognee cognee) {
        cognee.add(List.of(DataInput.text("x")), "ds").join();
        return cognee.datasets().list().join().stream()
                .filter(x -> "ds".equals(x.name())).findFirst().orElseThrow().id();
    }

    @Test
    void reembedIsRefusedWhenDatasetsShareAStore(@TempDir Path dir) {
        try (Cognee cognee = new Cognee(TestConfig.underTempDir(dir))) {
            String id = addDataset(cognee);
            CompletionException e = assertThrows(CompletionException.class,
                    () -> cognee.datasets().reembed(id).join());
            CogneeException cause = assertInstanceOf(CogneeException.class, e.getCause());
            assertEquals("VALIDATION_ERROR", cause.code());
            assertTrue(cause.getMessage().contains("backend access control off"),
                    cause.getMessage());
        }
    }

    @Test
    void reembedReturnsTheReembeddedDataset(@TempDir Path dir) {
        Map<String, Object> config = new LinkedHashMap<>(TestConfig.underTempDir(dir));
        config.put("enable_access_control", true);
        try (Cognee cognee = new Cognee(config)) {
            String id = addDataset(cognee);
            ReembeddedDataset result = cognee.datasets().reembed(id).join();
            assertNotNull(result.embeddingModel());
            assertFalse(result.embeddingModel().isEmpty());
            assertTrue(result.embeddingDimensions() > 0);
            assertNotNull(result.collections());
            assertTrue(result.rowsEmbedded() >= 0);
        }
    }
}
