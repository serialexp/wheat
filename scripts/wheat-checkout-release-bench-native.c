/* Count-only companion for wheat-checkout-release-bench. No injected failures. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <sys/stat.h>
#include <unistd.h>

#ifdef CHECKOUT_PROBE
int main(void) {
    int file = open("calibration-file", O_WRONLY | O_CREAT | O_EXCL, 0600);
    int directory = open(".", O_RDONLY | O_DIRECTORY);
    if (file < 0 || directory < 0 || write(file, "x", 1) != 1 || fsync(file) || fsync(directory))
        return 1;
#ifdef __APPLE__
    /* Exercise non-counted varargs forwarding with integer and pointer args. */
    char path[1024];
    if (fcntl(file, F_SETFD, FD_CLOEXEC) || fcntl(file, F_GETFD) != FD_CLOEXEC ||
        fcntl(file, F_GETPATH, path) || !path[0] || fcntl(file, F_FULLFSYNC))
        return 2;
#endif
    if (fsync(-1) != -1 || errno != EBADF)
        return 3;
    printf("%d %d\n", file, directory);
    return close(file) || close(directory);
}
#else
#include <dlfcn.h>
#include <execinfo.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdlib.h>
#ifdef __APPLE__
#include <mach-o/dyld.h>
#include <pthread.h>
#else
#include <link.h>
#include <sys/syscall.h>
#endif

static int output = -1;
static void *image;

static void emit(const char *row, size_t len) {
    ssize_t rc;
    do {
        rc = write(output, row, len);
    } while (rc < 0 && errno == EINTR);
    /* One write per record: workers cannot interleave partial records. */
    if (rc < 0 || (size_t)rc != len)
        _exit(121);
}

#ifndef __APPLE__
static int main_image(struct dl_phdr_info *info, size_t size, void *arg) {
    (void)size;
    (void)arg;
    if (info->dlpi_name[0] != '\0')
        return 0;
    /* dladdr gives the ELF mapping base, not the load bias for non-PIE. */
    for (int i = 0; i < info->dlpi_phnum; i++) {
        if (info->dlpi_phdr[i].p_type == PT_LOAD) {
            image = (void *)(info->dlpi_addr + info->dlpi_phdr[i].p_vaddr);
            return 1;
        }
    }
    return 1;
}
#endif

__attribute__((constructor)) static void setup(void) {
    const char *fd = getenv("WHEAT_CHECKOUT_NATIVE_FD");
    if (fd == NULL || (output = atoi(fd)) < 3 || fcntl(output, F_SETFD, FD_CLOEXEC) != 0)
        _exit(122);
#ifdef __APPLE__
    image = (void *)_dyld_get_image_header(0);
#else
    dl_iterate_phdr(main_image, NULL);
#endif
    if (image == NULL)
        _exit(123);
    char row[128];
    int len = snprintf(row, sizeof row, "start\t%jd\t%jx\n", (intmax_t)getpid(), (uintmax_t)(uintptr_t)image);
    emit(row, (size_t)len);
}

static struct stat observe(int fd) {
    struct stat identity = {0};
    int original_errno = errno;
    int rc;
    do {
        rc = fstat(fd, &identity);
    } while (rc < 0 && errno == EINTR);
    if (rc < 0 && errno != EBADF)
        _exit(124);
    errno = original_errno;
    return identity;
}

static int record(const char *op, int fd, struct stat identity, int rc) {
    int saved_errno = errno;
    if (output < 0)
        _exit(125);
    uint64_t tid = 0;
#ifdef __APPLE__
    if (pthread_threadid_np(NULL, &tid))
        _exit(126);
#else
    tid = (uint64_t)syscall(SYS_gettid);
#endif
    void *pcs[64];
    int frames = backtrace(pcs, (int)(sizeof pcs / sizeof *pcs));
    char row[2048];
    size_t len = (size_t)snprintf(row, sizeof row,
        "%" PRIu64 "\t%s\t%d\t%d\t%d\t%ju\t%ju\t%jo\t%jx\t",
        tid, op, fd, rc, rc < 0 ? saved_errno : 0,
        (uintmax_t)identity.st_dev, (uintmax_t)identity.st_ino, (uintmax_t)identity.st_mode,
        (uintmax_t)(uintptr_t)image);
    const char *separator = "";
    for (int i = 0; i < frames; i++) {
        Dl_info location;
        if (dladdr(pcs[i], &location) && location.dli_fbase == image) {
            len += (size_t)snprintf(row + len, sizeof row - len, "%s%jx", separator,
                                    (uintmax_t)((uintptr_t)pcs[i] - (uintptr_t)image));
            separator = ",";
        }
    }
    row[len++] = '\n';
    emit(row, len);
    errno = saved_errno;
    return rc;
}

#ifdef __APPLE__
/* Darwin's interpose section rewrites import bindings. The library's own
 * references resolve to the system implementation, so non-counted calls can
 * tail-branch without decoding or changing their variadic arguments. */
#define INTERPOSE(replacement, original)                                      \
    __attribute__((used)) static const struct { const void *new; const void *old; } \
    interpose_##original __attribute__((section("__DATA,__interpose"))) =     \
        { (const void *)&replacement, (const void *)&original }

static int checkout_fsync(int fd) {
    struct stat identity = observe(fd);
    return record("fsync", fd, identity, fsync(fd));
}
INTERPOSE(checkout_fsync, fsync);

int checkout_full_sync(int fd, int command) {
    struct stat identity = observe(fd);
    return record("F_FULLFSYNC", fd, identity, fcntl(fd, command));
}

#define STR1(v) #v
#define STR(v) STR1(v)
extern int checkout_fcntl(int fd, int command, ...);
#ifdef __arm64__
__asm__(".text\n.p2align 2\n_checkout_fcntl:\n"
        "cmp w1, #" STR(F_FULLFSYNC) "\n"
        "b.ne 1f\n"
        "b _checkout_full_sync\n"
        "1: b _fcntl\n");
#elif defined(__x86_64__)
__asm__(".text\n_checkout_fcntl:\n"
        "cmpl $" STR(F_FULLFSYNC) ", %esi\n"
        "jne 1f\n"
        "jmp _checkout_full_sync\n"
        "1: jmp _fcntl\n");
#else
#error unsupported Darwin architecture
#endif
INTERPOSE(checkout_fcntl, fcntl);
#else
/* Linux independently compares these completed syscalls with strace, so a
 * bypass of the libc symbols or a missed event makes the sample fail. */
#define WRAP(name)                                      \
    int name(int fd) {                                  \
        struct stat identity = observe(fd);             \
        int rc = (int)syscall(SYS_##name, fd);           \
        return record(#name, fd, identity, rc);         \
    }
WRAP(fsync)
WRAP(fdatasync)
WRAP(syncfs)
#endif
#endif
