/* Diagnostic-only process I/O census. The measured program gates the interval. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>
#include <dlfcn.h>

#ifdef TRANSFER_PROBE
/* Synthetic runner smoke; never accepted as a full-size transfer. */
static void make_dir(const char *path) {
    if (mkdir(path, 0700)) { perror(path); exit(1); }
}

static int sample_path(char path[PATH_MAX], const char *root, const char *leaf, int flags) {
    int len = snprintf(path, PATH_MAX, "%s/%s", root, leaf);
    if (len <= 0 || len >= PATH_MAX) exit(2);
    int fd = open(path, flags, 0600);
    if (fd < 0) { perror(path); exit(2); }
    return fd;
}

static void layout(const char *root) {
    char path[PATH_MAX];
    make_dir(root);
    snprintf(path, sizeof path, "%s/storage", root); make_dir(path);
    snprintf(path, sizeof path, "%s/storage/packed", root); make_dir(path);
}

int main(int argc, char **argv) {
    if (argc < 6 || strcmp(argv[2], "--input") || strcmp(argv[4], "--changes") || strcmp(argv[5], "30"))
        return 3;
    const char *input = argv[3];
    const char *payload = "storage/packed/active.segment";
    char path[PATH_MAX];
    if (!strcmp(argv[1], "seed")) {
        layout(input);
        int fd = sample_path(path, input, payload, O_WRONLY | O_CREAT | O_EXCL);
        return write(fd, "abcdefgh", 8) != 8 || close(fd);
    }
    if (argc != 8 || strcmp(argv[6], "--output")) return 4;
    const char *output = argv[7];
    const bool importing = !strcmp(argv[1], "import");
    char stage[PATH_MAX];
    if (importing) {
        layout(output);
        snprintf(path, sizeof path, "%s/.wheat-imports", output); make_dir(path);
        snprintf(path, sizeof path, "%s/.wheat-imports/id", output); make_dir(path);
        snprintf(stage, sizeof stage, "%s/.wheat-imports/id/.probe.wheat-stage-1.tmp", output);
    } else {
        snprintf(stage, sizeof stage, "%s.wheat-stage-1", output);
    }
    const bool diagnostic = getenv("WHEAT_TRANSFER_DIAGNOSTICS") != NULL;
    void (*begin)(void) = dlsym(RTLD_DEFAULT, "wheat_transfer_begin");
    void (*end)(void) = dlsym(RTLD_DEFAULT, "wheat_transfer_end");
    if (diagnostic && (!begin || !end)) return 5;
    int source = sample_path(path, input, payload, O_RDONLY);
    char bytes[8];
    if (read(source, bytes, 1) != 1) return 6; /* must not be counted */
    if (diagnostic) begin();
    layout(stage);
    int copied = sample_path(path, stage, payload, O_RDWR | O_CREAT | O_EXCL);
    int wal = sample_path(path, stage, "storage/packed/catalog-locator.sqlite3-wal", O_RDWR | O_CREAT | O_EXCL);
    if (pread(source, bytes, sizeof bytes, 0) != sizeof bytes ||
        write(copied, bytes, sizeof bytes) != sizeof bytes ||
        read(copied, bytes, sizeof bytes) != 0 ||
        pread(copied, bytes, sizeof bytes, 0) != sizeof bytes ||
        pwrite(wal, bytes, 4, 16) != 4 || write(wal, bytes, 2) != 2) return 7;
    char spill_path[PATH_MAX];
    int spill = sample_path(spill_path, stage, "etilqs_probe", O_WRONLY | O_CREAT | O_EXCL);
    if (pwrite(spill, bytes, 3, 9) != 3 || close(spill)) return 11;
    if (diagnostic) usleep(300000); /* hold resources across a sampling tick, not a speed limit */
    if (diagnostic) end();
    if (unlink(spill_path)) return 11;
    if (pread(source, bytes, sizeof bytes, 0) != sizeof bytes) return 8; /* not counted */
    if (unlink(path) || close(source) || close(copied) || close(wal)) return 9;
    if (!importing && rename(stage, output)) return 10;
    puts("{\"elapsed_ns\":1,\"peak_rss_bytes\":1,\"changes\":30,\"content_count\":30,\"content_bytes\":8,\"structure_files\":1}");
    return 0;
}
#else

/* Rust std and bundled SQLite use read/pread and write/pwrite. No backtraces,
 * per-call persistent records, or heap allocation. Paths are resolved from the
 * descriptor, not from the arguments of a potentially unrelated earlier open. */
enum scope { STAGE, INPUT, OUTPUT, SCOPES };
struct counts {
    _Atomic uint64_t payload_reads, payload_bytes, wal_writes, wal_bytes, wal_peak;
    _Atomic uint64_t temp_writes, temp_bytes, temp_peak;
};
static struct counts totals[SCOPES];
static const char *const labels[] = {"stage", "input", "output"};
static int report;
static const char *root;
static size_t root_len;
static _Atomic bool active;

#ifndef __APPLE__
static ssize_t (*real_read)(int, void *, size_t);
static ssize_t (*real_pread)(int, void *, size_t, off_t);
static ssize_t (*real_pread64)(int, void *, size_t, off64_t);
static ssize_t (*real_write)(int, const void *, size_t);
static ssize_t (*real_pwrite)(int, const void *, size_t, off_t);
static ssize_t (*real_pwrite64)(int, const void *, size_t, off64_t);
#else
#define real_read read
#define real_pread pread
#define real_write write
#define real_pwrite pwrite
#endif

__attribute__((constructor)) static void initialize(void) {
    const char *fd = getenv("WHEAT_TRANSFER_REPORT_FD");
    root = getenv("WHEAT_TRANSFER_SCRATCH");
    if (!fd || !root || root[0] != '/' || (report = atoi(fd)) < 3 ||
        fcntl(report, F_SETFD, FD_CLOEXEC))
        _exit(120);
    root_len = strlen(root);
#ifndef __APPLE__
#define LOOKUP(op) if (!(real_##op = dlsym(RTLD_NEXT, #op))) _exit(121)
    LOOKUP(read); LOOKUP(pread); LOOKUP(pread64);
    LOOKUP(write); LOOKUP(pwrite); LOOKUP(pwrite64);
#undef LOOKUP
#endif
}

static void emit(const char *line) {
    const size_t len = strlen(line);
    ssize_t n;
    do { n = real_write(report, line, len); } while (n < 0 && errno == EINTR);
    if (n < 0 || (size_t)n != len)
        _exit(122);
}

void wheat_transfer_begin(void) {
    emit("begin\n");
    atomic_store_explicit(&active, true, memory_order_release);
}

void wheat_transfer_end(void) {
    atomic_store_explicit(&active, false, memory_order_release);
    for (size_t i = 0; i < SCOPES; i++) {
        struct counts *c = &totals[i];
        char row[240];
        int n = snprintf(row, sizeof row, "%s\t%" PRIu64 "\t%" PRIu64 "\t%" PRIu64
            "\t%" PRIu64 "\t%" PRIu64 "\t%" PRIu64 "\t%" PRIu64 "\t%" PRIu64 "\n",
            labels[i], atomic_load(&c->payload_reads), atomic_load(&c->payload_bytes),
            atomic_load(&c->wal_writes), atomic_load(&c->wal_bytes), atomic_load(&c->wal_peak),
            atomic_load(&c->temp_writes), atomic_load(&c->temp_bytes), atomic_load(&c->temp_peak));
        if (n < 0 || (size_t)n >= sizeof row)
            _exit(123);
        emit(row);
    }
    emit("end\n");
}

static bool fd_path(int fd, char path[PATH_MAX]) {
#ifdef __APPLE__
    return fcntl(fd, F_GETPATH, path) == 0;
#else
    char link[64];
    int n = snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    if (n <= 0 || (size_t)n >= sizeof link)
        return false;
    ssize_t len = readlink(link, path, PATH_MAX - 1);
    if (len <= 0 || len >= PATH_MAX - 1)
        return false;
    path[len] = '\0';
    return true;
#endif
}

static bool has(const char *path, const char *prefix) {
    return strncmp(path, prefix, strlen(prefix)) == 0;
}

static void record_write(int fd, uint64_t transferred, _Atomic uint64_t *writes,
                         _Atomic uint64_t *bytes, _Atomic uint64_t *peak) {
    struct stat st;
    if (fstat(fd, &st) < 0 || st.st_size < 0)
        _exit(124);
    atomic_fetch_add_explicit(writes, 1, memory_order_relaxed);
    atomic_fetch_add_explicit(bytes, transferred, memory_order_relaxed);
    uint64_t old = atomic_load_explicit(peak, memory_order_relaxed);
    const uint64_t size = (uint64_t)st.st_size;
    while (old < size && !atomic_compare_exchange_weak_explicit(
        peak, &old, size, memory_order_relaxed, memory_order_relaxed)) {}
}

static void observe(int fd, ssize_t transferred, bool writing) {
    if (transferred <= 0 || fd == report || !atomic_load_explicit(&active, memory_order_acquire))
        return;
    int saved = errno;
    char path[PATH_MAX];
    if (!fd_path(fd, path) || !has(path, root) || path[root_len] != '/')
        goto done;
    const char *relative = path + root_len + 1;
    const char *scope_path = relative;
    enum scope scope = has(relative, "input/") ? INPUT : OUTPUT;
    const char *private_stage = strstr(relative, ".wheat-stage-");
    if (private_stage) {
        scope = STAGE;
        scope_path = strchr(private_stage, '/');
        if (!scope_path)
            goto done;
    }
    if (writing) {
        const char *leaf = strrchr(path, '/') + 1;
        struct counts *c = &totals[scope];
        if (!strcmp(leaf, "catalog-locator.sqlite3-wal") ||
            !strcmp(leaf, "catalog-locator.sqlite3-wal (deleted)"))
            record_write(fd, (uint64_t)transferred, &c->wal_writes, &c->wal_bytes, &c->wal_peak);
        else if (has(leaf, "etilqs_"))
            record_write(fd, (uint64_t)transferred, &c->temp_writes, &c->temp_bytes, &c->temp_peak);
    } else if (strstr(scope_path, "/storage/") &&
        (strstr(scope_path, "/packed/segments/") || strstr(scope_path, "/packed/active.segment") ||
            strstr(scope_path, "/packed/catalog/") || strstr(scope_path, "/loose-objects/") ||
            strstr(scope_path, "/loose-content/") || strstr(scope_path, "/content-generations/"))) {
        /* Reads of the already-copied structure are rereads; input reads are
         * counted separately. These exclude SQLite locator and bundle blobs. */
        atomic_fetch_add_explicit(&totals[scope].payload_reads, 1, memory_order_relaxed);
        atomic_fetch_add_explicit(&totals[scope].payload_bytes, (uint64_t)transferred, memory_order_relaxed);
    }
done:
    errno = saved;
}

#ifdef __APPLE__
#define WRAPPER(name) transfer_##name
#define INTERPOSE(name) \
    __attribute__((used)) static const struct { const void *replacement, *original; } \
    interpose_##name __attribute__((section("__DATA,__interpose"))) = \
    { (const void *)&WRAPPER(name), (const void *)&name };
#define LINKAGE static
#else
#define WRAPPER(name) name
#define INTERPOSE(name)
#define LINKAGE
#endif

#define IO(name, writing, buffer_type) \
    LINKAGE ssize_t WRAPPER(name)(int fd, buffer_type buf, size_t bytes) { \
        ssize_t n = real_##name(fd, buf, bytes); observe(fd, n, writing); return n; \
    } INTERPOSE(name)
#define POSITIONAL_IO(name, writing, buffer_type, offset_type) \
    LINKAGE ssize_t WRAPPER(name)(int fd, buffer_type buf, size_t bytes, offset_type offset) { \
        ssize_t n = real_##name(fd, buf, bytes, offset); observe(fd, n, writing); return n; \
    } INTERPOSE(name)

IO(read, false, void *)
IO(write, true, const void *)
POSITIONAL_IO(pread, false, void *, off_t)
POSITIONAL_IO(pwrite, true, const void *, off_t)
#ifndef __APPLE__
POSITIONAL_IO(pread64, false, void *, off64_t)
POSITIONAL_IO(pwrite64, true, const void *, off64_t)
#endif

#endif /* TRANSFER_PROBE */
