/*
 * The chonkfs-defined C ABI between the libfuse shim (chonkfs_fuse.c) and the
 * Rust side of chonkfs-mount-fuse.
 *
 * Rust never sees libfuse types (fuse_req_t, struct stat, fuse_file_info):
 * the shim translates every request into the plain structs below and calls a
 * ck_* function exported by Rust (src/ffi.rs). The layouts here must match
 * the #[repr(C)] structs in src/abi.rs; both sides assert the sizes.
 *
 * Conventions for ck_* functions:
 *   - `ud` is the userdata pointer given to chonkfs_fuse_new (Rust's session).
 *   - They return 0 or a positive errno value.
 *   - Byte strings are (pointer, length) pairs valid for the call only.
 *   - Output buffers are owned by the shim; Rust copies into them and keeps
 *     no pointer past the call.
 */
#ifndef CHONKFS_FUSE_H
#define CHONKFS_FUSE_H

#include <stddef.h>
#include <stdint.h>

struct ck_time {
	int64_t secs;
	int64_t nanos;
};

struct ck_ctx {
	uint32_t uid;
	uint32_t gid;
	uint32_t pid;
};

struct ck_attr {
	uint64_t ino;
	uint64_t size;
	uint64_t blocks;
	uint64_t rdev;
	struct ck_time atime;
	struct ck_time mtime;
	struct ck_time ctime;
	struct ck_time btime;
	uint32_t mode; /* file-type bits | permission bits */
	uint32_t nlink;
	uint32_t uid;
	uint32_t gid;
	uint32_t flags;
	uint32_t pad;
};

struct ck_entry {
	struct ck_attr attr;
	uint64_t generation;
	double attr_timeout;
	double entry_timeout;
};

struct ck_attr_reply {
	struct ck_attr attr;
	double timeout;
};

/* ck_setattr.valid bits: chonkfs's own, independent of FUSE_SET_ATTR_*. */
#define CK_SET_MODE (1u << 0)
#define CK_SET_UID (1u << 1)
#define CK_SET_GID (1u << 2)
#define CK_SET_SIZE (1u << 3)
#define CK_SET_ATIME (1u << 4)
#define CK_SET_ATIME_NOW (1u << 5)
#define CK_SET_MTIME (1u << 6)
#define CK_SET_MTIME_NOW (1u << 7)
#define CK_SET_CTIME (1u << 8)
#define CK_SET_BTIME (1u << 9)
#define CK_SET_FLAGS (1u << 10)

struct ck_setattr {
	uint32_t valid;
	uint32_t mode;
	uint32_t uid;
	uint32_t gid;
	uint64_t size;
	struct ck_time atime;
	struct ck_time mtime;
	struct ck_time ctime;
	struct ck_time btime;
	uint32_t flags;
	uint32_t pad;
};

struct ck_statfs {
	uint64_t blocks;
	uint64_t blocks_free;
	uint64_t blocks_avail;
	uint64_t files;
	uint64_t files_free;
	uint32_t block_size;
	uint32_t io_size;
};

_Static_assert(sizeof(struct ck_time) == 16, "ck_time layout");
_Static_assert(sizeof(struct ck_ctx) == 12, "ck_ctx layout");
_Static_assert(sizeof(struct ck_attr) == 120, "ck_attr layout");
_Static_assert(sizeof(struct ck_entry) == 144, "ck_entry layout");
_Static_assert(sizeof(struct ck_attr_reply) == 128, "ck_attr_reply layout");
_Static_assert(sizeof(struct ck_setattr) == 96, "ck_setattr layout");
_Static_assert(sizeof(struct ck_statfs) == 48, "ck_statfs layout");

/*
 * Adds one directory entry to the reply buffer behind `cookie`.
 * Returns 1 if it was added, 0 if the buffer is full (entry not consumed).
 */
typedef int (*ck_dir_add_fn)(void *cookie, const uint8_t *name, size_t len, uint64_t ino,
			     uint32_t mode, uint64_t next);

/* ---- Exported by Rust (src/ffi.rs) ---------------------------------------- */

int ck_case_insensitive(void *ud);
void ck_init(void *ud, uint32_t proto_major, uint32_t proto_minor, uint64_t capable_ext,
	     uint64_t want_ext, uint64_t capable_darwin, uint64_t want_darwin, int reply_buf_cleared,
	     int case_insensitive_accepted);
void ck_destroy(void *ud);
int ck_lookup(void *ud, uint64_t parent, const uint8_t *name, size_t len, struct ck_entry *out);
void ck_forget(void *ud, uint64_t ino, uint64_t count);
int ck_getattr(void *ud, uint64_t ino, uint64_t fh, struct ck_attr_reply *out);
int ck_setattr(void *ud, const struct ck_ctx *ctx, uint64_t ino, uint64_t fh,
	       const struct ck_setattr *set, struct ck_attr_reply *out);
int ck_readlink(void *ud, uint64_t ino, uint8_t *buf, size_t cap, size_t *len);
int ck_mknod(void *ud, const struct ck_ctx *ctx, uint64_t parent, const uint8_t *name, size_t len,
	     uint32_t mode, uint64_t rdev, struct ck_entry *out);
int ck_mkdir(void *ud, const struct ck_ctx *ctx, uint64_t parent, const uint8_t *name, size_t len,
	     uint32_t mode, struct ck_entry *out);
int ck_unlink(void *ud, const struct ck_ctx *ctx, uint64_t parent, const uint8_t *name, size_t len);
int ck_rmdir(void *ud, const struct ck_ctx *ctx, uint64_t parent, const uint8_t *name, size_t len);
int ck_symlink(void *ud, const struct ck_ctx *ctx, uint64_t parent, const uint8_t *name, size_t len,
	       const uint8_t *target, size_t target_len, struct ck_entry *out);
int ck_rename(void *ud, const struct ck_ctx *ctx, uint64_t parent, const uint8_t *name, size_t len,
	      uint64_t new_parent, const uint8_t *new_name, size_t new_len, uint32_t flags);
int ck_link(void *ud, const struct ck_ctx *ctx, uint64_t ino, uint64_t new_parent,
	    const uint8_t *new_name, size_t new_len, struct ck_entry *out);
int ck_open(void *ud, const struct ck_ctx *ctx, uint64_t ino, int32_t flags, uint64_t *fh);
int ck_create(void *ud, const struct ck_ctx *ctx, uint64_t parent, const uint8_t *name, size_t len,
	      uint32_t mode, int32_t flags, struct ck_entry *out, uint64_t *fh);
int ck_read(void *ud, uint64_t ino, uint64_t fh, int64_t offset, uint8_t *buf, size_t cap,
	    size_t *len);
int ck_write(void *ud, uint64_t ino, uint64_t fh, int64_t offset, const uint8_t *data, size_t len,
	     size_t *written);
int ck_flush(void *ud, uint64_t ino, uint64_t fh);
void ck_release(void *ud, uint64_t ino, uint64_t fh);
int ck_fsync(void *ud, uint64_t ino, uint64_t fh, int datasync);
int ck_opendir(void *ud, const struct ck_ctx *ctx, uint64_t ino, uint64_t *fh);
int ck_readdir(void *ud, uint64_t ino, uint64_t fh, int64_t offset, ck_dir_add_fn add,
	       void *cookie);
void ck_releasedir(void *ud, uint64_t ino, uint64_t fh);
int ck_fsyncdir(void *ud, uint64_t ino, uint64_t fh, int datasync);
int ck_statfs(void *ud, struct ck_statfs *out);
int ck_setxattr(void *ud, const struct ck_ctx *ctx, uint64_t ino, const uint8_t *name,
		size_t name_len, const uint8_t *value, size_t value_len, int32_t flags,
		uint32_t position);
int ck_getxattr(void *ud, uint64_t ino, const uint8_t *name, size_t name_len, uint32_t position,
		uint8_t *buf, size_t cap, size_t *len);
int ck_listxattr(void *ud, uint64_t ino, uint8_t *buf, size_t cap, size_t *len);
int ck_removexattr(void *ud, const struct ck_ctx *ctx, uint64_t ino, const uint8_t *name,
		   size_t name_len);

/* ---- Exported by the shim (chonkfs_fuse.c) ---------------------------------- */

/* A new low-level session with chonkfs's operations; NULL on failure. */
void *chonkfs_fuse_new(int argc, char **argv, void *ud);
/* 0 on success. */
int chonkfs_fuse_mount(void *se, const char *mountpoint);
/* Serves until the session ends (DESTROY); libfuse's return value. */
int chonkfs_fuse_loop(void *se, unsigned max_threads);
void chonkfs_fuse_unmount(void *se);
void chonkfs_fuse_destroy(void *se);
const char *chonkfs_fuse_pkgversion(void);

/*
 * Process-wide SIGINT/SIGTERM/SIGHUP handlers that write the signal number
 * as one byte to `fd`, plus SIGPIPE ignored. 0 on success, -1 if already
 * installed or sigaction failed (nothing changed then).
 */
int chonkfs_signals_install(int fd);
/* Restores the dispositions saved by chonkfs_signals_install. */
void chonkfs_signals_restore(void);
/* 1 if a handled signal arrived since chonkfs_signals_install. */
int chonkfs_signals_seen(void);
/* 1 if chonkfs's handler is the current SIGTERM disposition. */
int chonkfs_signals_active(void);

#endif
