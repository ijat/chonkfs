// libfuse (macFUSE) high-level adapter: forwards every op to the Rust MemFs shim.
#define FUSE_USE_VERSION 26
#include <fuse.h>
#include <errno.h>
#include <string.h>
#include <stdint.h>

typedef struct {
    uint64_t ino;
    uint32_t kind, mode, nlink, uid, gid;
    uint64_t size;
    int64_t atime[2], mtime[2], ctime[2], crtime[2];
} BkAttr;

int bk_getattr(const char *path, BkAttr *out);
int bk_getattr_ino(uint64_t ino, BkAttr *out);
int bk_readlink(const char *path, char *buf, size_t len);
int bk_create(const char *path, uint32_t mode, BkAttr *out);
int bk_mkdir(const char *path, uint32_t mode);
int bk_symlink(const char *target, const char *path);
int bk_unlink(const char *path);
int bk_rmdir(const char *path);
int bk_rename(const char *from, const char *to);
int bk_truncate(const char *path, uint64_t size);
int bk_truncate_ino(uint64_t ino, uint64_t size);
int bk_chmod(const char *path, uint32_t mode);
int bk_chown(const char *path, uint32_t uid, uint32_t gid);
int bk_utimens(const char *path, int64_t as, int64_t ans, int64_t ms, int64_t mns);
int bk_open(const char *path, uint64_t *ino);
int bk_read(uint64_t ino, char *buf, size_t size, uint64_t off);
int bk_write(uint64_t ino, const char *buf, size_t size, uint64_t off);
int bk_readdir(const char *path, int (*cb)(void *, const char *, const BkAttr *), void *ctx);

static void to_stat(const BkAttr *a, struct stat *s) {
    static const mode_t types[] = {S_IFREG, S_IFDIR, S_IFLNK};
    memset(s, 0, sizeof *s);
    s->st_ino = a->ino;
    s->st_mode = types[a->kind] | (a->mode & 07777);
    s->st_nlink = a->nlink;
    s->st_uid = a->uid;
    s->st_gid = a->gid;
    s->st_size = a->size;
    s->st_blocks = (a->size + 511) / 512;
    s->st_blksize = 4096;
    s->st_atimespec = (struct timespec){a->atime[0], a->atime[1]};
    s->st_mtimespec = (struct timespec){a->mtime[0], a->mtime[1]};
    s->st_ctimespec = (struct timespec){a->ctime[0], a->ctime[1]};
    s->st_birthtimespec = (struct timespec){a->crtime[0], a->crtime[1]};
}

static int op_getattr(const char *p, struct stat *s) {
    BkAttr a; int r = bk_getattr(p, &a); if (r == 0) to_stat(&a, s); return r;
}
static int op_fgetattr(const char *p, struct stat *s, struct fuse_file_info *fi) {
    BkAttr a; int r = bk_getattr_ino(fi->fh, &a); if (r == 0) to_stat(&a, s); return r;
}
static int op_readlink(const char *p, char *b, size_t n) { return bk_readlink(p, b, n); }
static int op_mkdir(const char *p, mode_t m) { return bk_mkdir(p, m); }
static int op_unlink(const char *p) { return bk_unlink(p); }
static int op_rmdir(const char *p) { return bk_rmdir(p); }
static int op_symlink(const char *t, const char *p) { return bk_symlink(t, p); }
static int op_rename(const char *f, const char *t) { return bk_rename(f, t); }
static int op_chmod(const char *p, mode_t m) { return bk_chmod(p, m); }
static int op_chown(const char *p, uid_t u, gid_t g) { return bk_chown(p, u, g); }
static int op_truncate(const char *p, off_t s) { return bk_truncate(p, s); }
static int op_ftruncate(const char *p, off_t s, struct fuse_file_info *fi) { return bk_truncate_ino(fi->fh, s); }
static int op_utimens(const char *p, const struct timespec tv[2]) {
    return bk_utimens(p, tv[0].tv_sec, tv[0].tv_nsec, tv[1].tv_sec, tv[1].tv_nsec);
}
static int op_mknod(const char *p, mode_t m, dev_t d) {
    if (!S_ISREG(m)) return -EPERM;
    return bk_create(p, m, NULL);
}
static int op_access(const char *p, int mask) { BkAttr a; return bk_getattr(p, &a); }
static int op_chflags(const char *p, uint32_t f) { return 0; }
static int op_settime(const char *p, const struct timespec *tv) { return 0; }
static int op_open(const char *p, struct fuse_file_info *fi) {
    uint64_t ino; int r = bk_open(p, &ino); if (r == 0) fi->fh = ino; return r;
}
static int op_create(const char *p, mode_t m, struct fuse_file_info *fi) {
    BkAttr a; int r = bk_create(p, m, &a); if (r == 0) fi->fh = a.ino; return r;
}
static int op_read(const char *p, char *b, size_t n, off_t o, struct fuse_file_info *fi) { return bk_read(fi->fh, b, n, o); }
static int op_write(const char *p, const char *b, size_t n, off_t o, struct fuse_file_info *fi) { return bk_write(fi->fh, b, n, o); }
static int op_ok(const char *p, struct fuse_file_info *fi) { return 0; }
static int op_fsync(const char *p, int d, struct fuse_file_info *fi) { return 0; }
static int op_statfs(const char *p, struct statvfs *s) {
    memset(s, 0, sizeof *s);
    s->f_bsize = s->f_frsize = 4096;
    s->f_blocks = 1 << 28; s->f_bfree = s->f_bavail = 1 << 27;
    s->f_files = 1 << 24; s->f_ffree = 1 << 23; s->f_namemax = 255;
    return 0;
}

struct fill_ctx { void *buf; fuse_fill_dir_t fill; };
static int fill_one(void *c, const char *name, const BkAttr *a) {
    struct fill_ctx *fc = c; struct stat s; to_stat(a, &s);
    return fc->fill(fc->buf, name, &s, 0);
}
static int op_readdir(const char *p, void *buf, fuse_fill_dir_t fill, off_t o, struct fuse_file_info *fi) {
    fill(buf, ".", NULL, 0);
    fill(buf, "..", NULL, 0);
    struct fill_ctx fc = {buf, fill};
    return bk_readdir(p, fill_one, &fc);
}

static struct fuse_operations ops = {
    .getattr = op_getattr, .fgetattr = op_fgetattr, .readlink = op_readlink, .mkdir = op_mkdir,
    .unlink = op_unlink, .rmdir = op_rmdir, .symlink = op_symlink, .rename = op_rename,
    .chmod = op_chmod, .chown = op_chown, .truncate = op_truncate, .ftruncate = op_ftruncate,
    .utimens = op_utimens, .open = op_open, .create = op_create, .read = op_read, .write = op_write,
    .flush = op_ok, .release = op_ok, .fsync = op_fsync, .statfs = op_statfs, .readdir = op_readdir,
    .mknod = op_mknod, .access = op_access, .chflags = op_chflags,
    .setcrtime = op_settime, .setbkuptime = op_settime, .setchgtime = op_settime,
    .flag_nullpath_ok = 0,
};

int bakeoff_fuse_main(int argc, char **argv) { return fuse_main(argc, argv, &ops, NULL); }
