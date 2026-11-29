/* A program that replaces malloc, as Bun's mimalloc does in Claude Code, and opens files while its
 * allocator is "starting up": every allocation then gets NULL. mimalloc reads files under /proc and
 * /sys with libc's open() on aarch64 (there is no open syscall there), so a preloaded shim that
 * allocates in its open hook gets NULL and Rust aborts with "memory allocation of N bytes failed"
 * (droidc #221). The shims must pass such opens through without allocating.
 *
 * Usage: startup-malloc PATH...  opens each PATH with open(), openat(AT_FDCWD) and fopen() while
 * allocation is refused (a missing PATH is fine: the failure path must not allocate either).
 * Exit 0, or 3 if anything asked for memory meanwhile (printing what). */
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

extern void *__libc_malloc(size_t);
extern void *__libc_calloc(size_t, size_t);
extern void *__libc_realloc(void *, size_t);
extern void *__libc_memalign(size_t, size_t);
extern void __libc_free(void *);

static volatile int starting;
static volatile size_t asked;

static int refuse(size_t n) {
    if (starting && !asked) asked = n ? n : 1;
    return starting;
}

void *malloc(size_t n) { return refuse(n) ? NULL : __libc_malloc(n); }
void *calloc(size_t a, size_t b) { return refuse(a * b) ? NULL : __libc_calloc(a, b); }
void *realloc(void *p, size_t n) { return refuse(n) ? NULL : __libc_realloc(p, n); }
void free(void *p) { __libc_free(p); }
void *memalign(size_t a, size_t n) { return refuse(n) ? NULL : __libc_memalign(a, n); }
void *aligned_alloc(size_t a, size_t n) { return memalign(a, n); }
int posix_memalign(void **out, size_t a, size_t n) {
    void *p = memalign(a, n);
    if (!p) return 12; /* ENOMEM */
    *out = p;
    return 0;
}

int main(int argc, char **argv) {
    starting = 1;
    for (int i = 1; i < argc; i++) {
        int fd = open(argv[i], O_RDONLY | O_CLOEXEC);
        if (fd >= 0) close(fd);
        fd = openat(AT_FDCWD, argv[i], O_RDONLY | O_CLOEXEC);
        if (fd >= 0) close(fd);
    }
    starting = 0;
    if (asked) {
        printf("allocated %zu bytes during start-up\n", (size_t)asked);
        return 3;
    }
    printf("ok\n");
    return 0;
}
