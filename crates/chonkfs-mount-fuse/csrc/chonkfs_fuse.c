/*
 * libfuse3 low-level shim for chonkfs: macFUSE's FSKit backend on macOS,
 * the kernel's FUSE through libfuse >= 3.17 on Linux.
 *
 * Every libfuse call lives here, because fuse_session_new and
 * fuse_session_loop_mt are version-selecting macros and the per-OS structs
 * are easiest to fill in C. Each callback converts its arguments into the
 * plain structs of chonkfs_fuse.h, calls the matching ck_* function in Rust
 * and sends the reply. The ck_* ABI is the same on every OS; the
 * `#if defined(__APPLE__)` sections cover only what libfuse itself spells
 * differently: attribute and entry structs, macFUSE's Darwin feature flags,
 * the BTIME/FLAGS setattr bits, the setattr/setxattr/getxattr signatures
 * and the statfs reply. The shim keeps no file-system state of its own; the
 * only globals are the signal plumbing, which is process-wide by nature.
 *
 * Behaviour verified on macFUSE 5.4.0 / libfuse 3.18.2 by spike r3
 * (spikes/r3-fuse-lowlevel/README.md); on Linux against libfuse 3.17.2.
 */
#define FUSE_USE_VERSION 318
#include <fuse_lowlevel.h>

#include <errno.h>
#include <signal.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "chonkfs_fuse.h"

#if defined(__APPLE__)
/* macFUSE replies with its own Darwin structs (birth time, BSD flags). */
typedef struct fuse_darwin_attr os_attr;
typedef struct fuse_darwin_entry_param os_entry;
#define ATTR_ATIME(a) ((a)->atimespec)
#define ATTR_MTIME(a) ((a)->mtimespec)
#define ATTR_CTIME(a) ((a)->ctimespec)
#define ATTR_MODE(a) ((a)->mode)
#define ATTR_UID(a) ((a)->uid)
#define ATTR_GID(a) ((a)->gid)
#define ATTR_SIZE(a) ((a)->size)
#else
#include <sys/stat.h>
#include <sys/statvfs.h>
/* Linux libfuse replies with struct stat (no birth time, no BSD flags). */
typedef struct stat os_attr;
typedef struct fuse_entry_param os_entry;
#define ATTR_ATIME(a) ((a)->st_atim)
#define ATTR_MTIME(a) ((a)->st_mtim)
#define ATTR_CTIME(a) ((a)->st_ctim)
#define ATTR_MODE(a) ((a)->st_mode)
#define ATTR_UID(a) ((a)->st_uid)
#define ATTR_GID(a) ((a)->st_gid)
#define ATTR_SIZE(a) ((a)->st_size)
#endif

/* Name buffers for fuse_add_direntry: names are at most 255 bytes. */
#define CK_NAME_MAX 255
/* Longest symlink target chonkfs stores, plus room for the NUL. */
#define CK_LINK_BUF 1025
/* st_blksize reported for every inode (as probed). */
#define CK_BLKSIZE 4096

static struct ck_ctx ctx_of(fuse_req_t req)
{
	struct ck_ctx c = { 0, 0, 0 };
	const struct fuse_ctx *f = fuse_req_ctx(req);
	if (f) {
		c.uid = (uint32_t)f->uid;
		c.gid = (uint32_t)f->gid;
		c.pid = (uint32_t)f->pid;
	}
	return c;
}

static uint64_t fh_of(const struct fuse_file_info *fi)
{
	return fi ? fi->fh : 0;
}

static const uint8_t *bytes(const char *s)
{
	return (const uint8_t *)s;
}

static struct timespec ts_out(struct ck_time t)
{
	struct timespec ts;
	ts.tv_sec = (time_t)t.secs;
	ts.tv_nsec = (long)t.nanos;
	return ts;
}

static struct ck_time ts_in(struct timespec ts)
{
	struct ck_time t;
	t.secs = (int64_t)ts.tv_sec;
	t.nanos = (int64_t)ts.tv_nsec;
	return t;
}

static void fill_attr(const struct ck_attr *s, os_attr *a)
{
	memset(a, 0, sizeof *a);
#if defined(__APPLE__)
	a->ino = (ino_t)s->ino;
	a->mode = (mode_t)s->mode;
	a->nlink = (nlink_t)s->nlink;
	a->uid = (uid_t)s->uid;
	a->gid = (gid_t)s->gid;
	a->rdev = (dev_t)s->rdev;
	a->atimespec = ts_out(s->atime);
	a->mtimespec = ts_out(s->mtime);
	a->ctimespec = ts_out(s->ctime);
	a->btimespec = ts_out(s->btime);
	a->size = (off_t)s->size;
	a->blocks = (blkcnt_t)s->blocks;
	a->blksize = CK_BLKSIZE;
	a->flags = s->flags;
#else
	a->st_ino = (ino_t)s->ino;
	a->st_mode = (mode_t)s->mode;
	a->st_nlink = (nlink_t)s->nlink;
	a->st_uid = (uid_t)s->uid;
	a->st_gid = (gid_t)s->gid;
	a->st_rdev = (dev_t)s->rdev;
	a->st_atim = ts_out(s->atime);
	a->st_mtim = ts_out(s->mtime);
	a->st_ctim = ts_out(s->ctime);
	a->st_size = (off_t)s->size;
	a->st_blocks = (blkcnt_t)s->blocks;
	a->st_blksize = CK_BLKSIZE;
#endif
}

static void fill_entry(const struct ck_entry *e, os_entry *p)
{
	memset(p, 0, sizeof *p);
	p->ino = (fuse_ino_t)e->attr.ino;
	p->generation = e->generation;
	fill_attr(&e->attr, &p->attr);
	p->attr_timeout = e->attr_timeout;
	p->entry_timeout = e->entry_timeout;
}

/* Replies to a call that hands out a lookup reference. */
static void reply_entry(fuse_req_t req, void *ud, int err, const struct ck_entry *e)
{
	if (err) {
		fuse_reply_err(req, err);
		return;
	}
	os_entry p;
	fill_entry(e, &p);
	if (fuse_reply_entry(req, &p) != 0)
		ck_forget(ud, e->attr.ino, 1); /* the kernel never got the reference */
}

static void reply_attr(fuse_req_t req, int err, const struct ck_attr_reply *r)
{
	if (err) {
		fuse_reply_err(req, err);
		return;
	}
	os_attr a;
	fill_attr(&r->attr, &a);
	fuse_reply_attr(req, &a, r->timeout);
}

/* ---- Lifecycle ---------------------------------------------------------- */

static void ll_init(void *ud, struct fuse_conn_info *conn)
{
#if defined(__APPLE__)
	/*
	 * REPLY_BUF (default on) makes every READ reply above 65,024 bytes fail
	 * with EIO under FSKit (spike r3, finding 2). It must be off; Rust
	 * refuses to serve if it is still set afterwards.
	 */
	fuse_darwin_unset_feature_flag(conn, FUSE_DARWIN_CAP_REPLY_BUF);
	int case_ok = 1;
	if (ck_case_insensitive(ud))
		case_ok = fuse_darwin_set_feature_flag(conn, FUSE_DARWIN_CAP_CASE_INSENSITIVE);
	/* THREAD_SAFE, RENAME_EXT, ACCESS_EXT and PAYLOAD_BUF stay at their
	 * defaults (as probed); FALLOCATE is never requested.
	 *
	 * Verified on want_darwin itself: fuse_darwin_get_feature_flag reports
	 * the kernel's capability (still set after the unset above on macFUSE
	 * 5.4.0), not what the file system asked for. */
	int reply_buf_cleared = (conn->want_darwin & FUSE_DARWIN_CAP_REPLY_BUF) == 0;
	ck_init(ud, conn->proto_major, conn->proto_minor, conn->capable_ext, conn->want_ext,
		conn->capable_darwin, conn->want_darwin, reply_buf_cleared, case_ok);
#else
	/*
	 * Writeback caching stays off whatever libfuse's default: with it the
	 * kernel would merge writes and send O_APPEND offsets of its own, which
	 * open_flags (it ignores O_APPEND) relies on not happening. Linux has
	 * no Darwin words: 0 for both, and the macOS-only checks pass.
	 * Case-insensitive matching is chonkfs's own; Linux has no flag for it.
	 */
	fuse_unset_feature_flag(conn, FUSE_CAP_WRITEBACK_CACHE);
	ck_init(ud, conn->proto_major, conn->proto_minor, conn->capable_ext, conn->want_ext, 0, 0,
		1, 1);
#endif
}

static void ll_destroy(void *ud)
{
	ck_destroy(ud);
}

/* ---- Namespace ---------------------------------------------------------- */

static void ll_lookup(fuse_req_t req, fuse_ino_t parent, const char *name)
{
	void *ud = fuse_req_userdata(req);
	struct ck_entry e;
	int err = ck_lookup(ud, parent, bytes(name), strlen(name), &e);
	reply_entry(req, ud, err, &e);
}

static void ll_forget(fuse_req_t req, fuse_ino_t ino, uint64_t nlookup)
{
	ck_forget(fuse_req_userdata(req), ino, nlookup);
	fuse_reply_none(req);
}

static void ll_forget_multi(fuse_req_t req, size_t count, struct fuse_forget_data *forgets)
{
	void *ud = fuse_req_userdata(req);
	for (size_t i = 0; i < count; i++)
		ck_forget(ud, forgets[i].ino, forgets[i].nlookup);
	fuse_reply_none(req);
}

static void ll_getattr(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	struct ck_attr_reply r;
	int err = ck_getattr(fuse_req_userdata(req), ino, fh_of(fi), &r);
	reply_attr(req, err, &r);
}

static void ll_setattr(fuse_req_t req, fuse_ino_t ino, os_attr *attr, int to_set,
		       struct fuse_file_info *fi)
{
	unsigned int bits = (unsigned int)to_set;
	struct ck_setattr s;
	memset(&s, 0, sizeof s);
	if (bits & FUSE_SET_ATTR_MODE) {
		s.valid |= CK_SET_MODE;
		s.mode = (uint32_t)ATTR_MODE(attr);
	}
	if (bits & FUSE_SET_ATTR_UID) {
		s.valid |= CK_SET_UID;
		s.uid = (uint32_t)ATTR_UID(attr);
	}
	if (bits & FUSE_SET_ATTR_GID) {
		s.valid |= CK_SET_GID;
		s.gid = (uint32_t)ATTR_GID(attr);
	}
	if (bits & FUSE_SET_ATTR_SIZE) {
		if (ATTR_SIZE(attr) < 0) {
			fuse_reply_err(req, EINVAL);
			return;
		}
		s.valid |= CK_SET_SIZE;
		s.size = (uint64_t)ATTR_SIZE(attr);
	}
	if (bits & FUSE_SET_ATTR_ATIME) {
		s.valid |= CK_SET_ATIME;
		s.atime = ts_in(ATTR_ATIME(attr));
	}
	if (bits & FUSE_SET_ATTR_ATIME_NOW)
		s.valid |= CK_SET_ATIME_NOW;
	if (bits & FUSE_SET_ATTR_MTIME) {
		s.valid |= CK_SET_MTIME;
		s.mtime = ts_in(ATTR_MTIME(attr));
	}
	if (bits & FUSE_SET_ATTR_MTIME_NOW)
		s.valid |= CK_SET_MTIME_NOW;
	if (bits & FUSE_SET_ATTR_CTIME) {
		s.valid |= CK_SET_CTIME;
		s.ctime = ts_in(ATTR_CTIME(attr));
	}
#if defined(__APPLE__)
	if (bits & FUSE_SET_ATTR_BTIME) {
		s.valid |= CK_SET_BTIME;
		s.btime = ts_in(attr->btimespec);
	}
	if (bits & (unsigned int)FUSE_SET_ATTR_FLAGS) {
		s.valid |= CK_SET_FLAGS;
		s.flags = (uint32_t)attr->flags;
	}
	/* FUSE_SET_ATTR_BKUPTIME is ignored: chonkfs stores no backup time. */
#endif
	struct ck_ctx c = ctx_of(req);
	struct ck_attr_reply r;
	int err = ck_setattr(fuse_req_userdata(req), &c, ino, fh_of(fi), &s, &r);
	reply_attr(req, err, &r);
}

static void ll_readlink(fuse_req_t req, fuse_ino_t ino)
{
	char buf[CK_LINK_BUF];
	size_t len = 0;
	int err = ck_readlink(fuse_req_userdata(req), ino, (uint8_t *)buf, sizeof buf - 1, &len);
	if (err) {
		fuse_reply_err(req, err);
		return;
	}
	buf[len] = '\0';
	fuse_reply_readlink(req, buf);
}

static void ll_mknod(fuse_req_t req, fuse_ino_t parent, const char *name, mode_t mode, dev_t rdev)
{
	void *ud = fuse_req_userdata(req);
	struct ck_ctx c = ctx_of(req);
	struct ck_entry e;
#if defined(__APPLE__)
	uint64_t dev = (uint64_t)(uint32_t)rdev; /* dev_t is a signed 32-bit int */
#else
	uint64_t dev = (uint64_t)rdev;
#endif
	int err = ck_mknod(ud, &c, parent, bytes(name), strlen(name), (uint32_t)mode, dev, &e);
	reply_entry(req, ud, err, &e);
}

static void ll_mkdir(fuse_req_t req, fuse_ino_t parent, const char *name, mode_t mode)
{
	void *ud = fuse_req_userdata(req);
	struct ck_ctx c = ctx_of(req);
	struct ck_entry e;
	int err = ck_mkdir(ud, &c, parent, bytes(name), strlen(name), (uint32_t)mode, &e);
	reply_entry(req, ud, err, &e);
}

static void ll_unlink(fuse_req_t req, fuse_ino_t parent, const char *name)
{
	struct ck_ctx c = ctx_of(req);
	fuse_reply_err(req, ck_unlink(fuse_req_userdata(req), &c, parent, bytes(name), strlen(name)));
}

static void ll_rmdir(fuse_req_t req, fuse_ino_t parent, const char *name)
{
	struct ck_ctx c = ctx_of(req);
	fuse_reply_err(req, ck_rmdir(fuse_req_userdata(req), &c, parent, bytes(name), strlen(name)));
}

static void ll_symlink(fuse_req_t req, const char *link, fuse_ino_t parent, const char *name)
{
	void *ud = fuse_req_userdata(req);
	struct ck_ctx c = ctx_of(req);
	struct ck_entry e;
	int err = ck_symlink(ud, &c, parent, bytes(name), strlen(name), bytes(link), strlen(link),
			     &e);
	reply_entry(req, ud, err, &e);
}

static void ll_rename(fuse_req_t req, fuse_ino_t parent, const char *name, fuse_ino_t newparent,
		      const char *newname, unsigned int flags)
{
	struct ck_ctx c = ctx_of(req);
	fuse_reply_err(req, ck_rename(fuse_req_userdata(req), &c, parent, bytes(name), strlen(name),
				      newparent, bytes(newname), strlen(newname), flags));
}

static void ll_link(fuse_req_t req, fuse_ino_t ino, fuse_ino_t newparent, const char *newname)
{
	void *ud = fuse_req_userdata(req);
	struct ck_ctx c = ctx_of(req);
	struct ck_entry e;
	int err = ck_link(ud, &c, ino, newparent, bytes(newname), strlen(newname), &e);
	reply_entry(req, ud, err, &e);
}

/* ---- Files -------------------------------------------------------------- */

static void ll_open(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	void *ud = fuse_req_userdata(req);
	struct ck_ctx c = ctx_of(req);
	uint64_t fh = 0;
	int err = ck_open(ud, &c, ino, (int32_t)fi->flags, &fh);
	if (err) {
		fuse_reply_err(req, err);
		return;
	}
	fi->fh = fh;
	if (fuse_reply_open(req, fi) != 0)
		ck_release(ud, ino, fh); /* the kernel never got the handle */
}

static void ll_create(fuse_req_t req, fuse_ino_t parent, const char *name, mode_t mode,
		      struct fuse_file_info *fi)
{
	void *ud = fuse_req_userdata(req);
	struct ck_ctx c = ctx_of(req);
	struct ck_entry e;
	uint64_t fh = 0;
	int err = ck_create(ud, &c, parent, bytes(name), strlen(name), (uint32_t)mode,
			    (int32_t)fi->flags, &e, &fh);
	if (err) {
		fuse_reply_err(req, err);
		return;
	}
	os_entry p;
	fill_entry(&e, &p);
	fi->fh = fh;
	if (fuse_reply_create(req, &p, fi) != 0) {
		/* The kernel got neither the reference nor the handle. */
		ck_forget(ud, e.attr.ino, 1);
		ck_release(ud, e.attr.ino, fh);
	}
}

static void ll_read(fuse_req_t req, fuse_ino_t ino, size_t size, off_t off,
		    struct fuse_file_info *fi)
{
	uint8_t *buf = malloc(size ? size : 1);
	if (!buf) {
		fuse_reply_err(req, ENOMEM);
		return;
	}
	size_t len = 0;
	int err = ck_read(fuse_req_userdata(req), ino, fh_of(fi), (int64_t)off, buf, size, &len);
	if (err)
		fuse_reply_err(req, err);
	else
		fuse_reply_buf(req, (const char *)buf, len);
	free(buf);
}

static void ll_write(fuse_req_t req, fuse_ino_t ino, const char *data, size_t size, off_t off,
		     struct fuse_file_info *fi)
{
	size_t written = 0;
	int err = ck_write(fuse_req_userdata(req), ino, fh_of(fi), (int64_t)off, bytes(data), size,
			   &written);
	if (err)
		fuse_reply_err(req, err);
	else
		fuse_reply_write(req, written);
}

static void ll_flush(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	fuse_reply_err(req, ck_flush(fuse_req_userdata(req), ino, fh_of(fi)));
}

static void ll_release(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	ck_release(fuse_req_userdata(req), ino, fh_of(fi));
	fuse_reply_err(req, 0);
}

static void ll_fsync(fuse_req_t req, fuse_ino_t ino, int datasync, struct fuse_file_info *fi)
{
	fuse_reply_err(req, ck_fsync(fuse_req_userdata(req), ino, fh_of(fi), datasync));
}

/* ---- Directories -------------------------------------------------------- */

struct dirbuf {
	fuse_req_t req;
	char *buf;
	size_t size;
	size_t used;
};

static int dir_add(void *cookie, const uint8_t *name, size_t len, uint64_t ino, uint32_t mode,
		   uint64_t next)
{
	struct dirbuf *b = cookie;
	if (len > CK_NAME_MAX)
		return 0; /* never produced by chonkfs-core; stop rather than truncate */
	char z[CK_NAME_MAX + 1];
	memcpy(z, name, len);
	z[len] = '\0';
	os_attr a;
	memset(&a, 0, sizeof a);
#if defined(__APPLE__)
	a.ino = (ino_t)ino;
	a.mode = (mode_t)mode;
#else
	a.st_ino = (ino_t)ino;
	a.st_mode = (mode_t)mode;
#endif
	size_t room = b->size - b->used;
	size_t need = fuse_add_direntry(b->req, b->buf + b->used, room, z, &a, (off_t)next);
	if (need > room)
		return 0;
	b->used += need;
	return 1;
}

static void ll_opendir(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	void *ud = fuse_req_userdata(req);
	struct ck_ctx c = ctx_of(req);
	uint64_t fh = 0;
	int err = ck_opendir(ud, &c, ino, &fh);
	if (err) {
		fuse_reply_err(req, err);
		return;
	}
	fi->fh = fh;
	if (fuse_reply_open(req, fi) != 0)
		ck_releasedir(ud, ino, fh);
}

static void ll_readdir(fuse_req_t req, fuse_ino_t ino, size_t size, off_t off,
		       struct fuse_file_info *fi)
{
	struct dirbuf b = { req, malloc(size ? size : 1), size, 0 };
	if (!b.buf) {
		fuse_reply_err(req, ENOMEM);
		return;
	}
	int err = ck_readdir(fuse_req_userdata(req), ino, fh_of(fi), (int64_t)off, dir_add, &b);
	if (err)
		fuse_reply_err(req, err);
	else
		fuse_reply_buf(req, b.buf, b.used);
	free(b.buf);
}

static void ll_releasedir(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	ck_releasedir(fuse_req_userdata(req), ino, fh_of(fi));
	fuse_reply_err(req, 0);
}

static void ll_fsyncdir(fuse_req_t req, fuse_ino_t ino, int datasync, struct fuse_file_info *fi)
{
	fuse_reply_err(req, ck_fsyncdir(fuse_req_userdata(req), ino, fh_of(fi), datasync));
}

/* ---- Volume ------------------------------------------------------------- */

static void ll_statfs(fuse_req_t req, fuse_ino_t ino)
{
	(void)ino;
	struct ck_statfs s;
	int err = ck_statfs(fuse_req_userdata(req), &s);
	if (err) {
		fuse_reply_err(req, err);
		return;
	}
#if defined(__APPLE__)
	struct statfs st;
	memset(&st, 0, sizeof st);
	st.f_bsize = s.block_size;
	st.f_iosize = (int32_t)s.io_size;
#else
	struct statvfs st;
	memset(&st, 0, sizeof st);
	/* Block counts are in f_frsize units; chonkfs's blocks are both. */
	st.f_bsize = s.block_size;
	st.f_frsize = s.block_size;
	st.f_favail = s.files_free;
	st.f_namemax = CK_NAME_MAX;
#endif
	st.f_blocks = s.blocks;
	st.f_bfree = s.blocks_free;
	st.f_bavail = s.blocks_avail;
	st.f_files = s.files;
	st.f_ffree = s.files_free;
	fuse_reply_statfs(req, &st);
}

static void ll_access(fuse_req_t req, fuse_ino_t ino, int mask)
{
	/* FSKit ignores ACCESS denials and asks once per stat (P5, P19):
	 * answer at once, without touching the volume (plan D24). */
	(void)ino;
	(void)mask;
	fuse_reply_err(req, 0);
}

/* ---- Extended attributes ------------------------------------------------ */

#if defined(__APPLE__)
static void ll_setxattr(fuse_req_t req, fuse_ino_t ino, const char *name, const char *value,
			size_t size, int flags, uint32_t position)
{
#else
/* Linux has no resource-fork offset: position is always 0. */
static void ll_setxattr(fuse_req_t req, fuse_ino_t ino, const char *name, const char *value,
			size_t size, int flags)
{
	const uint32_t position = 0;
#endif
	struct ck_ctx c = ctx_of(req);
	const uint8_t *v = value ? bytes(value) : bytes("");
	fuse_reply_err(req, ck_setxattr(fuse_req_userdata(req), &c, ino, bytes(name), strlen(name), v,
					value ? size : 0, (int32_t)flags, position));
}

#if defined(__APPLE__)
static void ll_getxattr(fuse_req_t req, fuse_ino_t ino, const char *name, size_t size,
			uint32_t position)
{
#else
static void ll_getxattr(fuse_req_t req, fuse_ino_t ino, const char *name, size_t size)
{
	const uint32_t position = 0;
#endif
	uint8_t *buf = malloc(size ? size : 1);
	if (!buf) {
		fuse_reply_err(req, ENOMEM);
		return;
	}
	size_t len = 0;
	int err = ck_getxattr(fuse_req_userdata(req), ino, bytes(name), strlen(name), position, buf,
			      size, &len);
	if (err)
		fuse_reply_err(req, err);
	else if (size == 0)
		fuse_reply_xattr(req, len);
	else
		fuse_reply_buf(req, (const char *)buf, len);
	free(buf);
}

static void ll_listxattr(fuse_req_t req, fuse_ino_t ino, size_t size)
{
	uint8_t *buf = malloc(size ? size : 1);
	if (!buf) {
		fuse_reply_err(req, ENOMEM);
		return;
	}
	size_t len = 0;
	int err = ck_listxattr(fuse_req_userdata(req), ino, buf, size, &len);
	if (err)
		fuse_reply_err(req, err);
	else if (size == 0)
		fuse_reply_xattr(req, len);
	else
		fuse_reply_buf(req, (const char *)buf, len);
	free(buf);
}

static void ll_removexattr(fuse_req_t req, fuse_ino_t ino, const char *name)
{
	struct ck_ctx c = ctx_of(req);
	fuse_reply_err(req,
		       ck_removexattr(fuse_req_userdata(req), &c, ino, bytes(name), strlen(name)));
}

/*
 * Left to libfuse's ENOSYS on purpose: getlk/setlk/flock (locks stay
 * kernel-local, plan D9), bmap, ioctl, poll, fallocate, readdirplus,
 * copy_file_range, lseek.
 */
static const struct fuse_lowlevel_ops ops = {
	.init = ll_init,
	.destroy = ll_destroy,
	.lookup = ll_lookup,
	.forget = ll_forget,
	.forget_multi = ll_forget_multi,
	.getattr = ll_getattr,
	.setattr = ll_setattr,
	.readlink = ll_readlink,
	.mknod = ll_mknod,
	.mkdir = ll_mkdir,
	.unlink = ll_unlink,
	.rmdir = ll_rmdir,
	.symlink = ll_symlink,
	.rename = ll_rename,
	.link = ll_link,
	.open = ll_open,
	.read = ll_read,
	.write = ll_write,
	.flush = ll_flush,
	.release = ll_release,
	.fsync = ll_fsync,
	.opendir = ll_opendir,
	.readdir = ll_readdir,
	.releasedir = ll_releasedir,
	.fsyncdir = ll_fsyncdir,
	.statfs = ll_statfs,
	.setxattr = ll_setxattr,
	.getxattr = ll_getxattr,
	.listxattr = ll_listxattr,
	.removexattr = ll_removexattr,
	.access = ll_access,
	.create = ll_create,
};

/* ---- Session ------------------------------------------------------------ */

void *chonkfs_fuse_new(int argc, char **argv, void *ud)
{
	struct fuse_args args = FUSE_ARGS_INIT(argc, argv);
	struct fuse_session *se = fuse_session_new(&args, &ops, sizeof ops, ud);
	fuse_opt_free_args(&args); /* frees only what libfuse allocated */
	return se;
}

int chonkfs_fuse_mount(void *se, const char *mountpoint)
{
	return fuse_session_mount(se, mountpoint);
}

int chonkfs_fuse_loop(void *se, unsigned max_threads)
{
	struct fuse_loop_config *cfg = fuse_loop_cfg_create();
	if (!cfg)
		return -ENOMEM;
	fuse_loop_cfg_set_max_threads(cfg, max_threads);
	int rc = fuse_session_loop_mt(se, cfg);
	fuse_loop_cfg_destroy(cfg);
	return rc;
}

void chonkfs_fuse_unmount(void *se)
{
	fuse_session_unmount(se);
}

void chonkfs_fuse_destroy(void *se)
{
	fuse_session_destroy(se);
}

const char *chonkfs_fuse_pkgversion(void)
{
	return fuse_pkgversion();
}

/* ---- Signals (plan D20) --------------------------------------------------
 *
 * The handler only writes the signal number to a pipe; a Rust thread turns
 * it into an unmount through the OS's tool (`/sbin/umount`, `fusermount3`),
 * so the daemon always unmounts before it exits. libfuse's own
 * fuse_set_signal_handlers is not used: it leaves the loop and unmounts
 * afterwards, a path never exercised under FSKit.
 */

static const int handled[] = { SIGINT, SIGTERM, SIGHUP };
#define N_HANDLED (sizeof handled / sizeof handled[0])

static volatile sig_atomic_t signal_fd = -1;
static volatile sig_atomic_t signal_seen = 0;
static int installed = 0;
static struct sigaction saved[N_HANDLED];
static struct sigaction saved_pipe;

static void on_signal(int sig)
{
	int saved_errno = errno;
	signal_seen = 1;
	int fd = signal_fd;
	if (fd >= 0) {
		unsigned char b = (unsigned char)sig;
		ssize_t n = write(fd, &b, 1); /* non-blocking; a full pipe already has a request */
		(void)n;
	}
	errno = saved_errno;
}

static void restore_first(size_t n)
{
	for (size_t i = 0; i < n; i++)
		sigaction(handled[i], &saved[i], NULL);
}

int chonkfs_signals_install(int fd)
{
	if (installed)
		return -1;
	struct sigaction sa;
	memset(&sa, 0, sizeof sa);
	sa.sa_handler = on_signal;
	sa.sa_flags = SA_RESTART;
	sigemptyset(&sa.sa_mask);
	for (size_t i = 0; i < N_HANDLED; i++)
		sigaddset(&sa.sa_mask, handled[i]);
	signal_seen = 0;
	signal_fd = fd;
	for (size_t i = 0; i < N_HANDLED; i++) {
		if (sigaction(handled[i], &sa, &saved[i]) != 0) {
			restore_first(i);
			signal_fd = -1;
			return -1;
		}
	}
	struct sigaction ign;
	memset(&ign, 0, sizeof ign);
	ign.sa_handler = SIG_IGN;
	sigemptyset(&ign.sa_mask);
	if (sigaction(SIGPIPE, &ign, &saved_pipe) != 0) {
		restore_first(N_HANDLED);
		signal_fd = -1;
		return -1;
	}
	installed = 1;
	return 0;
}

void chonkfs_signals_restore(void)
{
	if (!installed)
		return;
	restore_first(N_HANDLED);
	sigaction(SIGPIPE, &saved_pipe, NULL);
	signal_fd = -1;
	installed = 0;
}

int chonkfs_signals_seen(void)
{
	return signal_seen ? 1 : 0;
}

int chonkfs_signals_active(void)
{
	struct sigaction cur;
	if (sigaction(SIGTERM, NULL, &cur) != 0)
		return 0;
	return cur.sa_handler == on_signal ? 1 : 0;
}
