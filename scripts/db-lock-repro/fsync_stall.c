/*
 * LD_PRELOAD shim: replaces the device sync of the hcom database files with a
 * fixed stall, so every build sees the same fsync latency with no disk I/O.
 *
 *   fsync/fdatasync on a path containing "/hcom.db" (db, -wal, -shm):
 *     counted, sleeps FSYNC_STALL_MS instead of syncing (FSYNC_SPIKE_MS during
 *     the first second of every 60 s wall-clock window), returns 0.
 *   any other fd: passed through.
 *
 * Environment:
 *   FSYNC_STALL_MS   per-call stall, default 15
 *   FSYNC_SPIKE_MS   stall in the first second of each minute, default 1000
 *   FSYNC_COUNT_FILE shared 8-byte counter of intercepted calls (mmap)
 *
 * Linux only (/proc/self/fd). Build: cc -O2 -fPIC -shared -o fsync_stall.so fsync_stall.c -ldl
 */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <fcntl.h>
#include <limits.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

static volatile uint64_t *counter;
static long stall_ms = 15;
static long spike_ms = 1000;

__attribute__((constructor)) static void shim_init(void) {
    const char *v = getenv("FSYNC_STALL_MS");
    if (v && *v) stall_ms = atol(v);
    v = getenv("FSYNC_SPIKE_MS");
    if (v && *v) spike_ms = atol(v);
    v = getenv("FSYNC_COUNT_FILE");
    if (v && *v) {
        int fd = open(v, O_RDWR | O_CREAT | O_CLOEXEC, 0600);
        if (fd >= 0) {
            if (ftruncate(fd, sizeof(uint64_t)) == 0) {
                void *m = mmap(NULL, sizeof(uint64_t), PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
                if (m != MAP_FAILED) counter = (volatile uint64_t *)m;
            }
            close(fd);
        }
    }
}

static int is_db_fd(int fd) {
    char link[64], path[PATH_MAX];
    snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
    ssize_t n = readlink(link, path, sizeof path - 1);
    if (n <= 0) return 0;
    path[n] = 0;
    return strstr(path, "/hcom.db") != NULL;
}

static void stall(void) {
    struct timespec now;
    clock_gettime(CLOCK_REALTIME, &now);
    long ms = (now.tv_sec % 60 == 0) ? spike_ms : stall_ms;
    if (counter) __atomic_add_fetch(counter, 1, __ATOMIC_RELAXED);
    struct timespec d = {ms / 1000, (ms % 1000) * 1000000L};
    nanosleep(&d, NULL);
}

int fsync(int fd) {
    static int (*real)(int);
    if (!real) real = dlsym(RTLD_NEXT, "fsync");
    if (is_db_fd(fd)) {
        stall();
        return 0;
    }
    return real(fd);
}

int fdatasync(int fd) {
    static int (*real)(int);
    if (!real) real = dlsym(RTLD_NEXT, "fdatasync");
    if (is_db_fd(fd)) {
        stall();
        return 0;
    }
    return real(fd);
}
