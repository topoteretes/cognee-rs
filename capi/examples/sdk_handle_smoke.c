/*
 * sdk_handle_smoke.c — Phase 1b Tier-A smoke test for CgSdk handle lifecycle.
 *
 * Tests (no network, no LLM required):
 *   1. cg_api_version() == (CG_API_VERSION_MAJOR<<16)|CG_API_VERSION_MINOR (exact).
 *   2. cg_sdk_new(NULL)          — construct handle from env defaults.
 *   3. cg_sdk_new(settings_json) — construct handle from JSON settings
 *      (sets MOCK_EMBEDDING and tempdirs for isolation).
 *   4. cg_sdk_warm               — warms the services bundle via waiter.
 *   5. cg_sdk_owner_id           — returns a quoted UUID via waiter.
 *   6. cg_sdk_clone + cg_sdk_destroy — ref-counting sanity.
 *   7. cg_sdk_close              — releases the SQLite `-wal`/`-shm` sidecars
 *      synchronously and closes the handle for good (issue #132); and
 *      cg_sdk_destroy releases them when it drops the last reference.
 *
 * Environment:
 *   MOCK_EMBEDDING=true   — set via the JSON settings overlay in this test.
 *   OPENAI_URL / OPENAI_TOKEN — NOT required (mock embedding, dummy LLM key).
 *
 * The test sets temporary directories inside the OS temp dir so it does not
 * pollute the working directory and remains hermetic across repeated runs.
 *
 * Exit codes: 0 = all assertions passed, 1 = at least one failure.
 */

/* First: it sets _XOPEN_SOURCE for the system headers. */
#include "smoke_tmpdir.h" /* per-run temp dirs for step 8 */

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "cognee_sdk.h"

/* ── Helpers ──────────────────────────────────────────────────────────────── */

static int g_failures = 0;

#define ASSERT(cond, msg)                                           \
    do {                                                            \
        if (!(cond)) {                                              \
            fprintf(stderr, "FAIL [%s:%d]: %s\n",                  \
                    __FILE__, __LINE__, (msg));                     \
            g_failures++;                                           \
        }                                                           \
    } while (0)

#define ASSERT_EQ(a, b, msg)                                        \
    do {                                                            \
        if ((a) != (b)) {                                           \
            fprintf(stderr, "FAIL [%s:%d]: %s (got %d, want %d)\n",\
                    __FILE__, __LINE__, (msg), (int)(a), (int)(b)); \
            g_failures++;                                           \
        }                                                           \
    } while (0)

/** Whether a path exists and is readable (used for the WAL sidecar checks). */
static int file_exists(const char* path)
{
    FILE* f = fopen(path, "rb");
    if (!f) return 0;
    fclose(f);
    return 1;
}

/** Run an async op through the waiter.  Returns the op's CgErrorCode.
 *  Sets *out_result (caller must cg_string_destroy) on CG_OK. */
typedef void (*SdkOpFn)(const CgSdk*, CgSdkResultCallback, void*);

static CgErrorCode run_via_waiter(const CgSdk* sdk, SdkOpFn op,
                                  char** out_result)
{
    CgSdkWaiter* w = cg_sdk_waiter_new();
    if (!w) {
        fprintf(stderr, "cg_sdk_waiter_new() returned NULL\n");
        g_failures++;
        return CG_ERR_RUNTIME;
    }
    op(sdk, cg_sdk_waiter_callback, w);
    char* result = NULL;
    CgErrorCode code = cg_sdk_waiter_wait(w, &result);
    cg_sdk_waiter_destroy(w);
    if (out_result) {
        *out_result = result;
    } else {
        cg_string_destroy(result);
    }
    return code;
}

/* ── Main ─────────────────────────────────────────────────────────────────── */

int main(void)
{
    /* ── 1. Runtime init ─────────────────────────────────────────────────── */
    CgErrorCode rc = cg_init();
    ASSERT_EQ(rc, CG_OK, "cg_init() must succeed");

    /* ── 2. API version ──────────────────────────────────────────────────── */
    /* Assert exact equality against the header macros so that a header/Rust
     * source version skew is caught at test time (Phase 8 exit criterion). */
    uint32_t ver = cg_api_version();
    uint32_t expected_ver = ((uint32_t)CG_API_VERSION_MAJOR << 16) | (uint32_t)CG_API_VERSION_MINOR;
    ASSERT(ver == expected_ver,
           "cg_api_version() must equal (CG_API_VERSION_MAJOR<<16)|CG_API_VERSION_MINOR");
    printf("cg_api_version() = 0x%08x (major=%u minor=%u)  OK\n",
           ver, ver >> 16, ver & 0xffffu);

    /* ── 3. cg_sdk_new(NULL) ─────────────────────────────────────────────── */
    CgSdk* sdk_env = cg_sdk_new(NULL);
    ASSERT(sdk_env != NULL, "cg_sdk_new(NULL) must return non-NULL");

    /* ── 4. cg_sdk_new(settings_json) ───────────────────────────────────── */
    /*
     * Build a JSON settings overlay that:
     *   - sets MOCK_EMBEDDING mode (no ONNX model needed)
     *   - provides a dummy LLM key (warm does a network-free construction)
     * The test relies on MOCK_EMBEDDING=true being read from the env OR set
     * here.  We set it in the JSON overlay for hermetic testing.
     */
    /* Keys are snake_case to match the cognee ConfigManager
     * dispatcher. `vector_db_provider="mock"` selects the
     * `cognee_vector::MockVectorDB` adapter (registered behind the
     * `testing` Cargo feature, enabled by the C-API default features).
     * This keeps the smoke test hermetic post-T4 (Qdrant adapter moved
     * out of this repository; pgvector requires a real Postgres). T5 introduces a brute-force adapter and flips
     * the default to it so this overlay becomes optional. */
    const char* settings_json =
        "{"
        "  \"embedding_provider\": \"mock\","
        "  \"llm_api_key\": \"dummy-key-for-smoke-test\","
        "  \"vector_db_provider\": \"mock\""
        "}";

    CgSdk* sdk = cg_sdk_new(settings_json);
    ASSERT(sdk != NULL, "cg_sdk_new(settings_json) must return non-NULL");
    if (!sdk) {
        fprintf(stderr, "  last error: %s\n",
                cg_last_error_message() ? cg_last_error_message() : "(none)");
        /* Can't proceed without a valid handle. */
        cg_sdk_destroy(sdk_env);
        cg_shutdown();
        return 1;
    }
    printf("cg_sdk_new(settings_json)  OK\n");

    /* ── 5. cg_sdk_warm ──────────────────────────────────────────────────── */
    rc = run_via_waiter(sdk, cg_sdk_warm, NULL);
    ASSERT_EQ(rc, CG_OK, "cg_sdk_warm must return CG_OK");
    if (rc == CG_OK) {
        printf("cg_sdk_warm                OK\n");
    } else {
        fprintf(stderr, "  cg_sdk_warm code=%d\n", (int)rc);
    }

    /* ── 6. cg_sdk_owner_id ─────────────────────────────────────────────── */
    char* owner_json = NULL;
    rc = run_via_waiter(sdk, cg_sdk_owner_id, &owner_json);
    ASSERT_EQ(rc, CG_OK, "cg_sdk_owner_id must return CG_OK");
    if (rc == CG_OK) {
        ASSERT(owner_json != NULL, "owner_id result_json must not be NULL");
        /* Must be a quoted JSON string: starts and ends with '"'. */
        size_t len = owner_json ? strlen(owner_json) : 0;
        ASSERT(len >= 2, "owner_id JSON must have at least 2 chars (the quotes)");
        ASSERT(len >= 2 && owner_json[0] == '"' && owner_json[len - 1] == '"',
               "owner_id JSON must be a quoted string");
        printf("cg_sdk_owner_id            OK  (result=%s)\n",
               owner_json ? owner_json : "(null)");
    } else {
        fprintf(stderr, "  cg_sdk_owner_id code=%d\n", (int)rc);
    }
    cg_string_destroy(owner_json);

    /* ── 7. cg_sdk_clone + cg_sdk_destroy ───────────────────────────────── */
    CgSdk* sdk2 = cg_sdk_clone(sdk);
    ASSERT(sdk2 != NULL, "cg_sdk_clone must return non-NULL");
    /* Destroy original; the clone should keep state alive. */
    cg_sdk_destroy(sdk);
    sdk = NULL;
    /* Re-warm via the clone to confirm the Arc is still alive. */
    rc = run_via_waiter(sdk2, cg_sdk_warm, NULL);
    ASSERT_EQ(rc, CG_OK, "cg_sdk_warm on clone after original destroyed must succeed");
    if (rc == CG_OK) {
        printf("cg_sdk_clone + destroy     OK\n");
    }
    cg_sdk_destroy(sdk2);

    /* ── 8. cg_sdk_close releases the SQLite sidecars (issue #132) ───────── */
    /*
     * A warmed handle runs its relational database in WAL mode, which creates
     * `<db>-wal` and `<db>-shm` next to the file. Dropping the handle does not
     * reliably remove them — sqlx's pool destructor lets its connections tear
     * down concurrently and SQLite only unlinks the sidecars when the *last*
     * connection closes — so they used to be orphaned until process exit.
     * `cg_sdk_close` must leave nothing behind, synchronously, and must mark the
     * handle closed. A second handle repeats the check for the `cg_sdk_destroy`
     * path, which releases when it drops the last reference.
     */
    {
        int failures_before = g_failures;
        for (int use_close = 1; use_close >= 0; use_close--) {
            char run_dir[SMOKE_TMPDIR_PATH_MAX];
            if (smoke_tmpdir_create(use_close ? "handle_close" : "handle_destroy",
                                    run_dir, sizeof(run_dir)) != 0) {
                g_failures++;
                continue;
            }
            char sys_dir[SMOKE_TMPDIR_PATH_MAX + 16];
            char db_url[SMOKE_TMPDIR_PATH_MAX + 64];
            char wal[SMOKE_TMPDIR_PATH_MAX + 64];
            char shm[SMOKE_TMPDIR_PATH_MAX + 64];
            snprintf(sys_dir, sizeof(sys_dir), "%s/sys", run_dir);
            snprintf(db_url, sizeof(db_url), "sqlite:%s/cognee.db?mode=rwc", sys_dir);
            snprintf(wal, sizeof(wal), "%s/cognee.db-wal", sys_dir);
            snprintf(shm, sizeof(shm), "%s/cognee.db-shm", sys_dir);

            char settings_buf[2048];
            snprintf(settings_buf, sizeof(settings_buf),
                     "{"
                     "  \"embedding_provider\": \"mock\","
                     "  \"llm_api_key\": \"dummy-key-for-smoke-test\","
                     "  \"vector_db_provider\": \"mock\","
                     "  \"system_root_directory\": \"%s\","
                     "  \"data_root_directory\": \"%s/data\","
                     "  \"relational_db_url\": \"%s\""
                     "}",
                     sys_dir, sys_dir, db_url);

            CgSdk* sdk_wal = cg_sdk_new(settings_buf);
            ASSERT(sdk_wal != NULL, "cg_sdk_new(temp dirs) must return non-NULL");
            if (!sdk_wal) continue;

            rc = run_via_waiter(sdk_wal, cg_sdk_warm, NULL);
            ASSERT_EQ(rc, CG_OK, "warm on the temp-dir handle must succeed");
            ASSERT(file_exists(wal) && file_exists(shm),
                   "a warmed handle must have both WAL sidecars on disk");

            if (use_close) {
                cg_sdk_close(sdk_wal);
                ASSERT(!file_exists(wal), "cg_sdk_close must remove -wal");
                ASSERT(!file_exists(shm), "cg_sdk_close must remove -shm");
                /* Closed for good: an op afterwards must fail, not reopen. */
                rc = run_via_waiter(sdk_wal, cg_sdk_warm, NULL);
                ASSERT(rc != CG_OK, "warm after cg_sdk_close must fail");
                ASSERT(!file_exists(wal), "a failed op must not reopen the database");
                cg_sdk_close(sdk_wal); /* idempotent */
                cg_sdk_destroy(sdk_wal);
            } else {
                /* No explicit close: destroying the last reference releases. */
                cg_sdk_destroy(sdk_wal);
                ASSERT(!file_exists(wal), "cg_sdk_destroy (last ref) must remove -wal");
                ASSERT(!file_exists(shm), "cg_sdk_destroy (last ref) must remove -shm");
            }
            ASSERT(smoke_tmpdir_remove(run_dir) == 0,
                   "the per-run directory must be removable");
        }
        if (g_failures == failures_before) {
            printf("sdk sidecar release        OK  (cg_sdk_close + last-ref destroy)\n");
        }
    }

    /* ── 9. Cleanup ──────────────────────────────────────────────────────── */
    cg_sdk_destroy(sdk_env);
    cg_shutdown();

    /* ── Result ──────────────────────────────────────────────────────────── */
    if (g_failures == 0) {
        printf("\nPASSED (sdk_handle_smoke)\n");
        return 0;
    } else {
        fprintf(stderr, "\nFAILED: %d assertion(s) failed\n", g_failures);
        return 1;
    }
}
