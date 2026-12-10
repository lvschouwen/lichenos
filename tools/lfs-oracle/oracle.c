/* Host-only format oracle for the LittleFS backend (#840): upstream C littlefs v2.11.3 over a sparse image file.
 * Never linked into firmware; built by run.sh against a checkout of the upstream C sources (BSD-3-Clause, not in this
 * tree). The Rust test drives it in both directions: C verifies what Rust wrote, Rust verifies what C wrote.
 *
 *   oracle IMG BLOCKS format
 *   oracle IMG BLOCKS apply  < ops        mkdir P | put P SIZE SEED | append P SIZE SEED | rm P | mv A B
 *   oracle IMG BLOCKS verify < manifest   d P | f P SIZE SEED   (the tree must match exactly, content included)
 *
 * File content is a function of (SEED, offset): byte = ((off & 255) * 31 + SEED + (off >> 8)) & 255, the same
 * pattern the Rust side uses, so a manifest needs no data.
 */
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "lfs.h"

static int fd;

static int dev_read(const struct lfs_config *c, lfs_block_t b, lfs_off_t off, void *buf, lfs_size_t n) {
    ssize_t r = pread(fd, buf, n, (off_t)b * c->block_size + off);
    if (r < 0) return LFS_ERR_IO;
    if ((lfs_size_t)r < n) memset((char *)buf + r, 0, n - (lfs_size_t)r); /* beyond a short sparse file: zeros */
    return 0;
}
static int dev_prog(const struct lfs_config *c, lfs_block_t b, lfs_off_t off, const void *buf, lfs_size_t n) {
    return pwrite(fd, buf, n, (off_t)b * c->block_size + off) == (ssize_t)n ? 0 : LFS_ERR_IO;
}
static int dev_erase(const struct lfs_config *c, lfs_block_t b) { (void)c; (void)b; return 0; }
static int dev_sync(const struct lfs_config *c) { (void)c; return fsync(fd); }

static struct lfs_config cfg = {
    .read = dev_read, .prog = dev_prog, .erase = dev_erase, .sync = dev_sync,
    .read_size = 512, .prog_size = 512, .block_size = 4096,
    .cache_size = 4096, .lookahead_size = 8192, .block_cycles = -1,
};
static lfs_t lfs;

static uint8_t pat(unsigned seed, uint64_t off) { return (uint8_t)(((off & 255) * 31 + seed + (off >> 8)) & 255); }

#define CHECK(call) do { int e_ = (call); if (e_ < 0) { fprintf(stderr, "oracle: %s -> %d\n", #call, e_); exit(2); } } while (0)

static void put_bytes(const char *path, uint64_t from, uint64_t size, unsigned seed, int flags) {
    lfs_file_t f;
    CHECK(lfs_file_open(&lfs, &f, path, flags));
    uint8_t buf[3000];
    for (uint64_t done = 0; done < size;) {
        uint64_t n = size - done < sizeof buf ? size - done : sizeof buf;
        for (uint64_t i = 0; i < n; i++) buf[i] = pat(seed, from + done + i);
        if (lfs_file_write(&lfs, &f, buf, (lfs_size_t)n) != (lfs_ssize_t)n) { fprintf(stderr, "oracle: short write %s\n", path); exit(2); }
        done += n;
    }
    CHECK(lfs_file_close(&lfs, &f));
}

static int apply(void) {
    char line[1024], a[512], b[512];
    unsigned long size; unsigned seed;
    while (fgets(line, sizeof line, stdin)) {
        if (sscanf(line, "mkdir %511s", a) == 1) CHECK(lfs_mkdir(&lfs, a));
        else if (sscanf(line, "put %511s %lu %u", a, &size, &seed) == 3) put_bytes(a, 0, size, seed, LFS_O_WRONLY | LFS_O_CREAT | LFS_O_TRUNC);
        else if (sscanf(line, "append %511s %lu %u", a, &size, &seed) == 3) {
            struct lfs_info st;
            CHECK(lfs_stat(&lfs, a, &st));
            put_bytes(a, st.size, size, seed, LFS_O_WRONLY | LFS_O_APPEND);
        }
        else if (sscanf(line, "rm %511s", a) == 1) CHECK(lfs_remove(&lfs, a));
        else if (sscanf(line, "mv %511s %511s", a, b) == 2) CHECK(lfs_rename(&lfs, a, b));
        else { fprintf(stderr, "oracle: bad op %s", line); return 2; }
    }
    return 0;
}

/* The manifest, in memory: at most a few hundred entries. */
struct want { char path[512]; char kind; unsigned long size; unsigned seed; int seen; };
static struct want want[4096];
static int nwant;

static int verify_file(struct want *w) {
    lfs_file_t f;
    CHECK(lfs_file_open(&lfs, &f, w->path, LFS_O_RDONLY));
    uint8_t buf[3000];
    uint64_t off = 0;
    for (;;) {
        lfs_ssize_t n = lfs_file_read(&lfs, &f, buf, sizeof buf);
        CHECK(n);
        if (n == 0) break;
        for (lfs_ssize_t i = 0; i < n; i++)
            if (buf[i] != pat(w->seed, off + i)) { printf("MISMATCH %s: byte %llu differs\n", w->path, (unsigned long long)(off + i)); lfs_file_close(&lfs, &f); return 1; }
        off += (uint64_t)n;
    }
    CHECK(lfs_file_close(&lfs, &f));
    if (off != w->size) { printf("MISMATCH %s: read %llu bytes, manifest says %lu\n", w->path, (unsigned long long)off, w->size); return 1; }
    return 0;
}

static int walk(const char *dir, int *bad) {
    lfs_dir_t d;
    CHECK(lfs_dir_open(&lfs, &d, dir));
    struct lfs_info info;
    for (;;) {
        int r = lfs_dir_read(&lfs, &d, &info);
        CHECK(r);
        if (r == 0) break;
        if (!strcmp(info.name, ".") || !strcmp(info.name, "..")) continue;
        char path[512];
        snprintf(path, sizeof path, "%s%s%s", dir, strcmp(dir, "/") ? "/" : "", info.name);
        struct want *w = NULL;
        for (int i = 0; i < nwant; i++) if (!strcmp(want[i].path, path)) w = &want[i];
        if (!w) { printf("EXTRA %s\n", path); (*bad)++; continue; }
        w->seen = 1;
        if ((info.type == LFS_TYPE_DIR) != (w->kind == 'd')) { printf("MISMATCH %s: wrong kind\n", path); (*bad)++; continue; }
        if (info.type == LFS_TYPE_DIR) walk(path, bad);
        else if (info.size != w->size) { printf("MISMATCH %s: size %u, manifest %lu\n", path, (unsigned)info.size, w->size); (*bad)++; }
        else *bad += verify_file(w);
    }
    CHECK(lfs_dir_close(&lfs, &d));
    return 0;
}

static int verify(void) {
    char line[1024];
    while (fgets(line, sizeof line, stdin) && nwant < 4096) {
        struct want *w = &want[nwant];
        if (sscanf(line, "d %511s", w->path) == 1) w->kind = 'd';
        else if (sscanf(line, "f %511s %lu %u", w->path, &w->size, &w->seed) == 3) w->kind = 'f';
        else continue;
        nwant++;
    }
    int bad = 0;
    walk("/", &bad);
    for (int i = 0; i < nwant; i++) if (!want[i].seen) { printf("MISSING %s\n", want[i].path); bad++; }
    printf(bad ? "VERIFY FAILED (%d)\n" : "VERIFY OK (%d entries)\n", bad ? bad : nwant);
    return bad ? 1 : 0;
}

int main(int argc, char **argv) {
    if (argc != 4) { fprintf(stderr, "usage: oracle IMG BLOCKS format|apply|verify\n"); return 2; }
    fd = open(argv[1], O_RDWR | O_CREAT, 0600);
    if (fd < 0) { perror("open"); return 2; }
    cfg.block_count = (lfs_size_t)strtoul(argv[2], NULL, 10);
    if (!strcmp(argv[3], "format")) { CHECK(lfs_format(&lfs, &cfg)); return 0; }
    CHECK(lfs_mount(&lfs, &cfg));
    int rc = !strcmp(argv[3], "apply") ? apply() : !strcmp(argv[3], "verify") ? verify() : 2;
    CHECK(lfs_unmount(&lfs));
    return rc;
}
