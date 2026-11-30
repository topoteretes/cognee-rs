/*
 * smoke_tmpdir.h — per-run temp directories for the C API smoke examples.
 *
 * Each example that opens stores (the Ladybug graph, SQLite, file storage)
 * creates them in a fresh mkdtemp(3) directory under $TMPDIR (default /tmp)
 * and removes it again at exit, on the failure paths too via atexit(3). A
 * fixed or pid-named path is shared with earlier runs: a store an older
 * Ladybug left there makes the warm fail (SDK-1694 O12), and pids recycle.
 *
 * POSIX only (mkdtemp, nftw). The smoke examples are built and run only by
 * capi/scripts/check.sh, on Linux in CI (ci.yml `capi-check`); no workflow
 * builds them on Windows.
 *
 * Include this header before any other header, so _XOPEN_SOURCE takes
 * effect for the system headers.
 */
#ifndef COGNEE_SMOKE_TMPDIR_H
#define COGNEE_SMOKE_TMPDIR_H

#if defined(_WIN32)
#  error "the C API smoke examples are POSIX-only (mkdtemp, nftw)"
#endif

/* mkdtemp(3) and nftw(3) are POSIX.1-2008 / XSI; ask for them explicitly so
 * a strict -std=c99 build still declares them. */
#ifndef _XOPEN_SOURCE
#  define _XOPEN_SOURCE 700
#endif

#include <errno.h>
#include <ftw.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#define SMOKE_TMPDIR_MAX 8
#define SMOKE_TMPDIR_PATH_MAX 512

/* Directories this process created and has not removed yet. */
static char g_smoke_tmpdirs[SMOKE_TMPDIR_MAX][SMOKE_TMPDIR_PATH_MAX];
static int g_smoke_tmpdir_atexit_registered = 0;

static int smoke_tmpdir_remove_entry(const char* path, const struct stat* sb,
                                     int flag, struct FTW* ftw)
{
    (void)sb;
    (void)flag;
    (void)ftw;
    return remove(path);
}

/** Remove `dir` and everything in it, and forget it. 0 on success. */
static inline int smoke_tmpdir_remove(const char* dir)
{
    if (!dir || dir[0] == '\0') return 0;
    char path[SMOKE_TMPDIR_PATH_MAX];
    snprintf(path, sizeof(path), "%s", dir);
    /* FTW_DEPTH visits a directory's entries before the directory itself;
     * FTW_PHYS never follows a symlink out of the tree. */
    if (nftw(path, smoke_tmpdir_remove_entry, 16, FTW_DEPTH | FTW_PHYS) != 0) {
        fprintf(stderr, "smoke_tmpdir: could not remove %s: %s\n", path,
                strerror(errno));
        return -1;
    }
    for (int i = 0; i < SMOKE_TMPDIR_MAX; i++) {
        if (strcmp(g_smoke_tmpdirs[i], path) == 0) g_smoke_tmpdirs[i][0] = '\0';
    }
    return 0;
}

/** Remove every directory still registered; also used by atexit(3). */
static inline int smoke_tmpdir_remove_all(void)
{
    int rc = 0;
    for (int i = 0; i < SMOKE_TMPDIR_MAX; i++) {
        if (g_smoke_tmpdirs[i][0] != '\0' &&
            smoke_tmpdir_remove(g_smoke_tmpdirs[i]) != 0) {
            rc = -1;
        }
    }
    return rc;
}

static void smoke_tmpdir_at_exit(void)
{
    (void)smoke_tmpdir_remove_all();
}

/**
 * Create `$TMPDIR/cg_smoke_<tag>_XXXXXX` and write its path to `out`.
 * It is removed at exit unless smoke_tmpdir_remove() removed it first.
 * 0 on success, -1 (with a message on stderr) otherwise.
 */
static inline int smoke_tmpdir_create(const char* tag, char* out, size_t out_len)
{
    int slot = -1;
    for (int i = 0; i < SMOKE_TMPDIR_MAX; i++) {
        if (g_smoke_tmpdirs[i][0] == '\0') {
            slot = i;
            break;
        }
    }
    const char* tmp = getenv("TMPDIR");
    if (!tmp || tmp[0] == '\0') tmp = "/tmp";
    char path[SMOKE_TMPDIR_PATH_MAX];
    int n = snprintf(path, sizeof(path), "%s/cg_smoke_%s_XXXXXX", tmp, tag);
    if (slot < 0 || n < 0 || (size_t)n >= sizeof(path) || (size_t)n >= out_len) {
        fprintf(stderr, "smoke_tmpdir: no room for a temp dir under %s\n", tmp);
        return -1;
    }
    if (!mkdtemp(path)) {
        fprintf(stderr, "smoke_tmpdir: could not create a temp dir under %s: %s\n",
                tmp, strerror(errno));
        return -1;
    }
    if (!g_smoke_tmpdir_atexit_registered) {
        atexit(smoke_tmpdir_at_exit);
        g_smoke_tmpdir_atexit_registered = 1;
    }
    snprintf(g_smoke_tmpdirs[slot], SMOKE_TMPDIR_PATH_MAX, "%s", path);
    snprintf(out, out_len, "%s", path);
    return 0;
}

#endif /* COGNEE_SMOKE_TMPDIR_H */
