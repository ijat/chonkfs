// Spike r3: minimal libfuse3 low-level in-memory file system for probing
// macFUSE's FSKit backend. Logs every callback (thread, request context, fh,
// offsets, sizes) to stderr. Throwaway: global mutex, linear lookups, leaks.
//
// Environment knobs (read at startup):
//   PROBE_CAPS     comma list: thread_safe,case_insensitive,rename_ext
//   PROBE_TIMEOUT  attr/entry timeout in seconds (default 1.0)
//   PROBE_READ_SLEEP_MS  sleep inside read() to make concurrency visible
//   PROBE_QUIET    if set, log only init/destroy/summary (for timing runs)
//   PROBE_CAPS_OFF comma list of default-on Darwin caps to switch off
//   PROBE_PRELOAD  N: create files p0..p(N-1) of 64 KiB at startup (data
//                  that never passed through the kernel's cache)
//   PROBE_PRELOAD_SIZE  bytes per preloaded file (default 65536)
//   PROBE_USE_REPLY_BUF  read() copies into fuse_darwin_req_get_reply_buf()
//   PROBE_ACCESS_ENOSYS  access() replies ENOSYS instead of allowing everything
//   PROBE_ACCESS_DENY000 access() denies any non-zero mask on mode-000 nodes
//   PROBE_WRITE_SLEEP_MS sleep inside write() (is write(2) synchronous?)
//   PROBE_NO_ACCESS  leave the access() op unimplemented (NULL)
//   PROBE_INO_OFFSET  add this to the ino reported in attributes (st_ino test)

#define FUSE_USE_VERSION 318
#include <fuse_lowlevel.h>

#include <errno.h>
#include <stdarg.h>
#include <sys/xattr.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <sys/mount.h>
#include <time.h>
#include <unistd.h>

#define MAX_NODES 200000
#define MAX_XATTRS 16

struct xattr {
	char name[128];
	char *value;
	size_t size;
};

struct node {
	fuse_ino_t ino;
	fuse_ino_t parent;
	char name[256];
	int linked;
	mode_t mode;
	nlink_t nlink;
	uid_t uid;
	gid_t gid;
	char *data;
	size_t size;
	size_t cap;
	struct timespec atime, mtime, ctime, btime;
	uint32_t flags;
	struct xattr xattrs[MAX_XATTRS];
	int nxattrs;
};

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static struct node *nodes[MAX_NODES];
static fuse_ino_t next_ino = 2;
static double timeout = 1.0;
static int case_insensitive;
static int read_sleep_ms;
static int quiet;
static fuse_ino_t ino_offset;
static uint64_t next_fh = 100;

static atomic_int inflight;
static atomic_int max_inflight;
static atomic_long counts[64];
static pthread_mutex_t tids_lock = PTHREAD_MUTEX_INITIALIZER;
static uint64_t tids[256];
static int ntids;

enum op {
	OP_LOOKUP, OP_FORGET, OP_GETATTR, OP_SETATTR, OP_READLINK, OP_MKNOD,
	OP_MKDIR, OP_UNLINK, OP_RMDIR, OP_SYMLINK, OP_RENAME, OP_LINK, OP_OPEN,
	OP_READ, OP_WRITE, OP_FLUSH, OP_RELEASE, OP_FSYNC, OP_OPENDIR,
	OP_READDIR, OP_RELEASEDIR, OP_FSYNCDIR, OP_STATFS, OP_SETXATTR,
	OP_GETXATTR, OP_LISTXATTR, OP_REMOVEXATTR, OP_ACCESS, OP_CREATE,
	OP_GETLK, OP_SETLK, OP_FLOCK, OP_FORGET_MULTI, OP_FALLOCATE,
	OP_READDIRPLUS, OP_LSEEK, OP_COUNT
};
static const char *op_names[OP_COUNT] = {
	"LOOKUP", "FORGET", "GETATTR", "SETATTR", "READLINK", "MKNOD",
	"MKDIR", "UNLINK", "RMDIR", "SYMLINK", "RENAME", "LINK", "OPEN",
	"READ", "WRITE", "FLUSH", "RELEASE", "FSYNC", "OPENDIR",
	"READDIR", "RELEASEDIR", "FSYNCDIR", "STATFS", "SETXATTR",
	"GETXATTR", "LISTXATTR", "REMOVEXATTR", "ACCESS", "CREATE",
	"GETLK", "SETLK", "FLOCK", "FORGET_MULTI", "FALLOCATE",
	"READDIRPLUS", "LSEEK"
};

static uint64_t tid(void)
{
	uint64_t t = 0;
	pthread_threadid_np(NULL, &t);
	return t;
}

static void note_tid(uint64_t t)
{
	pthread_mutex_lock(&tids_lock);
	for (int i = 0; i < ntids; i++)
		if (tids[i] == t)
			goto out;
	if (ntids < 256)
		tids[ntids++] = t;
out:
	pthread_mutex_unlock(&tids_lock);
}

// Every callback brackets its body with enter()/leave() so the summary can
// report peak concurrency and distinct threads.
static void enter(enum op op, fuse_req_t req, fuse_ino_t ino, const char *fmt, ...)
	__attribute__((format(printf, 4, 5)));
static void enter(enum op op, fuse_req_t req, fuse_ino_t ino, const char *fmt, ...)
{
	int now = atomic_fetch_add(&inflight, 1) + 1;
	int prev = atomic_load(&max_inflight);
	while (now > prev && !atomic_compare_exchange_weak(&max_inflight, &prev, now))
		;
	atomic_fetch_add(&counts[op], 1);
	uint64_t t = tid();
	note_tid(t);
	if (quiet)
		return;
	const struct fuse_ctx *c = req ? fuse_req_ctx(req) : NULL;
	struct timespec ts;
	clock_gettime(CLOCK_REALTIME, &ts);
	char extra[512] = "";
	va_list ap;
	va_start(ap, fmt);
	vsnprintf(extra, sizeof extra, fmt, ap);
	va_end(ap);
	fprintf(stderr, "%ld.%06ld tid=%llu inflight=%d %s ino=%llu uid=%d gid=%d pid=%d umask=%03o %s\n",
		(long)ts.tv_sec, ts.tv_nsec / 1000, (unsigned long long)t, now,
		op_names[op], (unsigned long long)ino,
		c ? (int)c->uid : -1, c ? (int)c->gid : -1, c ? (int)c->pid : -1,
		c ? (unsigned)c->umask : 0, extra);
}

static void leave(void)
{
	atomic_fetch_sub(&inflight, 1);
}

static struct timespec now_ts(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_REALTIME, &ts);
	return ts;
}

static struct node *get(fuse_ino_t ino)
{
	if (ino == 0 || ino >= MAX_NODES)
		return NULL;
	return nodes[ino];
}

static struct node *new_node(fuse_req_t req, fuse_ino_t parent, const char *name, mode_t mode)
{
	if (next_ino >= MAX_NODES)
		return NULL;
	struct node *n = calloc(1, sizeof *n);
	if (!n)
		return NULL;
	const struct fuse_ctx *c = fuse_req_ctx(req);
	n->ino = next_ino++;
	n->parent = parent;
	snprintf(n->name, sizeof n->name, "%s", name);
	n->linked = 1;
	n->mode = mode;
	n->nlink = S_ISDIR(mode) ? 2 : 1;
	n->uid = c->uid;
	n->gid = c->gid;
	n->atime = n->mtime = n->ctime = n->btime = now_ts();
	nodes[n->ino] = n;
	return n;
}

static int name_eq(const char *a, const char *b)
{
	return case_insensitive ? strcasecmp(a, b) == 0 : strcmp(a, b) == 0;
}

static struct node *find_child(fuse_ino_t parent, const char *name)
{
	for (fuse_ino_t i = 1; i < next_ino; i++) {
		struct node *n = nodes[i];
		if (n && n->linked && n->parent == parent && n->ino != parent &&
		    name_eq(n->name, name))
			return n;
	}
	return NULL;
}

static void fill_attr(const struct node *n, struct fuse_darwin_attr *a)
{
	memset(a, 0, sizeof *a);
	a->ino = n->ino + ino_offset;
	a->mode = n->mode;
	a->nlink = n->nlink;
	a->uid = n->uid;
	a->gid = n->gid;
	a->size = (off_t)n->size;
	a->blocks = (blkcnt_t)((n->size + 511) / 512);
	a->blksize = 4096;
	a->atimespec = n->atime;
	a->mtimespec = n->mtime;
	a->ctimespec = n->ctime;
	a->btimespec = n->btime;
	a->flags = n->flags;
}

static void fill_entry(const struct node *n, struct fuse_darwin_entry_param *e)
{
	memset(e, 0, sizeof *e);
	e->ino = n->ino;
	e->generation = 1;
	fill_attr(n, &e->attr);
	e->attr_timeout = timeout;
	e->entry_timeout = timeout;
}

static void p_init(void *ud, struct fuse_conn_info *conn)
{
	(void)ud;
	fprintf(stderr, "INIT tid=%llu proto=%u.%u capable=0x%llx want=0x%llx capable_ext=0x%llx want_ext=0x%llx "
		"capable_darwin=0x%llx want_darwin=0x%llx max_write=%u max_read=%u max_readahead=%u max_background=%u\n",
		(unsigned long long)tid(), conn->proto_major, conn->proto_minor,
		(unsigned long long)conn->capable, (unsigned long long)conn->want,
		(unsigned long long)conn->capable_ext, (unsigned long long)conn->want_ext,
		(unsigned long long)conn->capable_darwin, (unsigned long long)conn->want_darwin,
		conn->max_write, conn->max_read, conn->max_readahead, conn->max_background);
	const char *caps = getenv("PROBE_CAPS");
	if (caps) {
		struct { const char *name; uint64_t flag; } tab[] = {
			{ "thread_safe", FUSE_DARWIN_CAP_THREAD_SAFE },
			{ "case_insensitive", FUSE_DARWIN_CAP_CASE_INSENSITIVE },
			{ "rename_ext", FUSE_DARWIN_CAP_RENAME_EXT },
		};
		for (size_t i = 0; i < sizeof tab / sizeof tab[0]; i++) {
			if (strstr(caps, tab[i].name)) {
				bool ok = fuse_darwin_set_feature_flag(conn, tab[i].flag);
				fprintf(stderr, "INIT set_darwin_flag %s -> %s\n", tab[i].name, ok ? "accepted" : "REJECTED");
			}
		}
	}
	const char *off = getenv("PROBE_CAPS_OFF");
	if (off) {
		if (strstr(off, "thread_safe"))
			fuse_darwin_unset_feature_flag(conn, FUSE_DARWIN_CAP_THREAD_SAFE);
		if (strstr(off, "rename_ext"))
			fuse_darwin_unset_feature_flag(conn, FUSE_DARWIN_CAP_RENAME_EXT);
		if (strstr(off, "access_ext"))
			fuse_darwin_unset_feature_flag(conn, FUSE_DARWIN_CAP_ACCESS_EXT);
		if (strstr(off, "reply_buf"))
			fuse_darwin_unset_feature_flag(conn, FUSE_DARWIN_CAP_REPLY_BUF);
		if (strstr(off, "payload_buf"))
			fuse_darwin_unset_feature_flag(conn, FUSE_DARWIN_CAP_PAYLOAD_BUF);
	}
	fprintf(stderr, "INIT after: want_darwin=0x%llx\n", (unsigned long long)conn->want_darwin);
}

static void p_destroy(void *ud)
{
	(void)ud;
	fprintf(stderr, "DESTROY tid=%llu\n", (unsigned long long)tid());
}

static void p_lookup(fuse_req_t req, fuse_ino_t parent, const char *name)
{
	enter(OP_LOOKUP, req, parent, "name=%s", name);
	pthread_mutex_lock(&lock);
	struct node *n = find_child(parent, name);
	struct fuse_darwin_entry_param e;
	if (n)
		fill_entry(n, &e);
	pthread_mutex_unlock(&lock);
	if (n)
		fuse_reply_entry(req, &e);
	else
		fuse_reply_err(req, ENOENT);
	leave();
}

static void p_forget(fuse_req_t req, fuse_ino_t ino, uint64_t nlookup)
{
	enter(OP_FORGET, req, ino, "nlookup=%llu", (unsigned long long)nlookup);
	fuse_reply_none(req);
	leave();
}

static void p_forget_multi(fuse_req_t req, size_t count, struct fuse_forget_data *f)
{
	enter(OP_FORGET_MULTI, req, 0, "count=%zu first_ino=%llu", count,
	      count ? (unsigned long long)f[0].ino : 0ULL);
	fuse_reply_none(req);
	leave();
}

static void p_getattr(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	enter(OP_GETATTR, req, ino, "fi=%s fh=%llu", fi ? "yes" : "NULL", fi ? (unsigned long long)fi->fh : 0ULL);
	pthread_mutex_lock(&lock);
	struct node *n = get(ino);
	struct fuse_darwin_attr a;
	if (n)
		fill_attr(n, &a);
	pthread_mutex_unlock(&lock);
	if (n)
		fuse_reply_attr(req, &a, timeout);
	else
		fuse_reply_err(req, ENOENT);
	leave();
}

static void p_setattr(fuse_req_t req, fuse_ino_t ino, struct fuse_darwin_attr *attr, int to_set,
		      struct fuse_file_info *fi)
{
	enter(OP_SETATTR, req, ino, "to_set=0x%x mode=%o size=%lld uid=%d gid=%d flags=0x%x fi=%s",
	      to_set, attr->mode, (long long)attr->size, attr->uid, attr->gid, attr->flags, fi ? "yes" : "NULL");
	pthread_mutex_lock(&lock);
	struct node *n = get(ino);
	struct fuse_darwin_attr a;
	if (n) {
		if (to_set & FUSE_SET_ATTR_MODE)
			n->mode = (n->mode & S_IFMT) | (attr->mode & 07777);
		if (to_set & FUSE_SET_ATTR_UID)
			n->uid = attr->uid;
		if (to_set & FUSE_SET_ATTR_GID)
			n->gid = attr->gid;
		if (to_set & FUSE_SET_ATTR_SIZE) {
			size_t sz = (size_t)attr->size;
			if (sz > n->cap) {
				n->data = realloc(n->data, sz);
				n->cap = sz;
			}
			if (sz > n->size)
				memset(n->data + n->size, 0, sz - n->size);
			n->size = sz;
			n->mtime = now_ts();
		}
		if (to_set & FUSE_SET_ATTR_ATIME)
			n->atime = attr->atimespec;
		if (to_set & FUSE_SET_ATTR_MTIME)
			n->mtime = attr->mtimespec;
		if (to_set & FUSE_SET_ATTR_ATIME_NOW)
			n->atime = now_ts();
		if (to_set & FUSE_SET_ATTR_MTIME_NOW)
			n->mtime = now_ts();
		if (to_set & FUSE_SET_ATTR_BTIME)
			n->btime = attr->btimespec;
		if (to_set & FUSE_SET_ATTR_FLAGS)
			n->flags = attr->flags;
		n->ctime = now_ts();
		fill_attr(n, &a);
	}
	pthread_mutex_unlock(&lock);
	if (n)
		fuse_reply_attr(req, &a, timeout);
	else
		fuse_reply_err(req, ENOENT);
	leave();
}

static void make_entry(fuse_req_t req, fuse_ino_t parent, const char *name, mode_t mode,
		       const char *target, struct fuse_file_info *fi)
{
	pthread_mutex_lock(&lock);
	int err = 0;
	struct node *n = NULL;
	struct fuse_darwin_entry_param e;
	struct node *p = get(parent);
	if (!p)
		err = ENOENT;
	else if (find_child(parent, name))
		err = EEXIST;
	else if (!(n = new_node(req, parent, name, mode)))
		err = ENOSPC;
	else {
		if (target) {
			n->data = strdup(target);
			n->size = n->cap = strlen(target);
		}
		if (S_ISDIR(mode))
			p->nlink++;
		p->mtime = p->ctime = now_ts();
		fill_entry(n, &e);
		if (fi)
			fi->fh = next_fh++;
	}
	pthread_mutex_unlock(&lock);
	if (err)
		fuse_reply_err(req, err);
	else if (fi)
		fuse_reply_create(req, &e, fi);
	else
		fuse_reply_entry(req, &e);
}

static void p_mknod(fuse_req_t req, fuse_ino_t parent, const char *name, mode_t mode, dev_t rdev)
{
	enter(OP_MKNOD, req, parent, "name=%s mode=%o rdev=%d", name, mode, (int)rdev);
	make_entry(req, parent, name, mode, NULL, NULL);
	leave();
}

static void p_mkdir(fuse_req_t req, fuse_ino_t parent, const char *name, mode_t mode)
{
	enter(OP_MKDIR, req, parent, "name=%s mode=%o", name, mode);
	make_entry(req, parent, name, S_IFDIR | (mode & 07777), NULL, NULL);
	leave();
}

static void p_symlink(fuse_req_t req, const char *link, fuse_ino_t parent, const char *name)
{
	enter(OP_SYMLINK, req, parent, "name=%s target=%s", name, link);
	make_entry(req, parent, name, S_IFLNK | 0755, link, NULL);
	leave();
}

static void p_create(fuse_req_t req, fuse_ino_t parent, const char *name, mode_t mode,
		     struct fuse_file_info *fi)
{
	enter(OP_CREATE, req, parent, "name=%s mode=%o flags=0x%x", name, mode, fi->flags);
	make_entry(req, parent, name, S_IFREG | (mode & 07777), NULL, fi);
	leave();
}

static void p_readlink(fuse_req_t req, fuse_ino_t ino)
{
	enter(OP_READLINK, req, ino, "");
	pthread_mutex_lock(&lock);
	struct node *n = get(ino);
	char buf[1024] = "";
	if (n && n->data)
		snprintf(buf, sizeof buf, "%.*s", (int)n->size, n->data);
	pthread_mutex_unlock(&lock);
	if (n)
		fuse_reply_readlink(req, buf);
	else
		fuse_reply_err(req, ENOENT);
	leave();
}

static void remove_entry(fuse_req_t req, fuse_ino_t parent, const char *name, int dir)
{
	pthread_mutex_lock(&lock);
	int err = 0;
	struct node *n = find_child(parent, name);
	if (!n)
		err = ENOENT;
	else if (dir && !S_ISDIR(n->mode))
		err = ENOTDIR;
	else if (!dir && S_ISDIR(n->mode))
		err = EPERM;
	else if (dir) {
		for (fuse_ino_t i = 2; i < next_ino; i++)
			if (nodes[i] && nodes[i]->linked && nodes[i]->parent == n->ino) {
				err = ENOTEMPTY;
				break;
			}
	}
	if (!err) {
		n->linked = 0;
		n->nlink = 0;
		if (dir)
			nodes[parent]->nlink--;
		nodes[parent]->mtime = nodes[parent]->ctime = now_ts();
	}
	pthread_mutex_unlock(&lock);
	fuse_reply_err(req, err);
}

static void p_unlink(fuse_req_t req, fuse_ino_t parent, const char *name)
{
	enter(OP_UNLINK, req, parent, "name=%s", name);
	remove_entry(req, parent, name, 0);
	leave();
}

static void p_rmdir(fuse_req_t req, fuse_ino_t parent, const char *name)
{
	enter(OP_RMDIR, req, parent, "name=%s", name);
	remove_entry(req, parent, name, 1);
	leave();
}

static void p_rename(fuse_req_t req, fuse_ino_t parent, const char *name, fuse_ino_t newparent,
		     const char *newname, unsigned int flags)
{
	enter(OP_RENAME, req, parent, "name=%s newparent=%llu newname=%s flags=0x%x", name,
	      (unsigned long long)newparent, newname, flags);
	pthread_mutex_lock(&lock);
	int err = 0;
	struct node *src = find_child(parent, name);
	struct node *dst = find_child(newparent, newname);
	if (!src)
		err = ENOENT;
	else if ((flags & RENAME_EXCL) && dst && dst != src)
		err = EEXIST;
	else if ((flags & RENAME_SWAP) && !dst)
		err = ENOENT;
	else if (flags & RENAME_SWAP) {
		struct node tmp = *src;
		src->parent = dst->parent;
		snprintf(src->name, sizeof src->name, "%s", dst->name);
		dst->parent = tmp.parent;
		snprintf(dst->name, sizeof dst->name, "%s", tmp.name);
	} else {
		if (dst && dst != src) {
			dst->linked = 0;
			dst->nlink = 0;
		}
		src->parent = newparent;
		snprintf(src->name, sizeof src->name, "%s", newname);
		src->ctime = now_ts();
	}
	pthread_mutex_unlock(&lock);
	fuse_reply_err(req, err);
	leave();
}

static void p_link(fuse_req_t req, fuse_ino_t ino, fuse_ino_t newparent, const char *newname)
{
	enter(OP_LINK, req, ino, "newparent=%llu newname=%s", (unsigned long long)newparent, newname);
	fuse_reply_err(req, ENOTSUP);
	leave();
}

static void p_open(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	pthread_mutex_lock(&lock);
	uint64_t fh = next_fh++;
	pthread_mutex_unlock(&lock);
	enter(OP_OPEN, req, ino, "flags=0x%x -> fh=%llu", fi->flags, (unsigned long long)fh);
	fi->fh = fh;
	fuse_reply_open(req, fi);
	leave();
}

static void p_read(fuse_req_t req, fuse_ino_t ino, size_t size, off_t off, struct fuse_file_info *fi)
{
	enter(OP_READ, req, ino, "size=%zu off=%lld fi=%s fh=%llu flags=0x%x", size, (long long)off,
	      fi ? "yes" : "NULL", fi ? (unsigned long long)fi->fh : 0ULL, fi ? fi->flags : 0);
	if (read_sleep_ms)
		usleep((useconds_t)read_sleep_ms * 1000);
	pthread_mutex_lock(&lock);
	struct node *n = get(ino);
	char *buf = NULL;
	size_t len = 0;
	if (n && (size_t)off < n->size) {
		len = n->size - (size_t)off;
		if (len > size)
			len = size;
		buf = malloc(len);
		memcpy(buf, n->data + off, len);
	}
	pthread_mutex_unlock(&lock);
	char *rbuf = NULL;
	size_t rsize = 0;
	int rb = getenv("PROBE_USE_REPLY_BUF") ? fuse_darwin_req_get_reply_buf(req, &rbuf, &rsize) : -1;
	if (getenv("PROBE_USE_REPLY_BUF") && !quiet)
		fprintf(stderr, "READ reply_buf rc=%d size=%zu len=%zu\n", rb, rsize, len);
	if (!n)
		fuse_reply_err(req, ENOENT);
	else if (rb == 0 && rsize >= len) {
		memcpy(rbuf, buf, len);
		int r = fuse_reply_buf(req, rbuf, len);
		if (!quiet)
			fprintf(stderr, "READ reply via reply_buf -> %d\n", r);
	} else {
		int r = fuse_reply_buf(req, buf, len);
		if (r && !quiet)
			fprintf(stderr, "READ fuse_reply_buf(len=%zu) -> %d\n", len, r);
	}
	free(buf);
	leave();
}

static void p_write(fuse_req_t req, fuse_ino_t ino, const char *wbuf, size_t size, off_t off,
		    struct fuse_file_info *fi)
{
	enter(OP_WRITE, req, ino, "size=%zu off=%lld fi=%s fh=%llu flags=0x%x writepage=%d", size,
	      (long long)off, fi ? "yes" : "NULL", fi ? (unsigned long long)fi->fh : 0ULL,
	      fi ? fi->flags : 0, fi ? fi->writepage : 0);
	if (getenv("PROBE_WRITE_SLEEP_MS"))
		usleep((useconds_t)atoi(getenv("PROBE_WRITE_SLEEP_MS")) * 1000);
	pthread_mutex_lock(&lock);
	struct node *n = get(ino);
	if (n) {
		size_t end = (size_t)off + size;
		if (end > n->cap) {
			size_t cap = end * 2;
			n->data = realloc(n->data, cap);
			memset(n->data + n->cap, 0, cap - n->cap);
			n->cap = cap;
		}
		if ((size_t)off > n->size)
			memset(n->data + n->size, 0, (size_t)off - n->size);
		memcpy(n->data + off, wbuf, size);
		if (end > n->size)
			n->size = end;
		n->mtime = n->ctime = now_ts();
	}
	pthread_mutex_unlock(&lock);
	if (n)
		fuse_reply_write(req, size);
	else
		fuse_reply_err(req, ENOENT);
	leave();
}

static void p_flush(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	enter(OP_FLUSH, req, ino, "fh=%llu", (unsigned long long)fi->fh);
	fuse_reply_err(req, 0);
	leave();
}

static void p_release(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	enter(OP_RELEASE, req, ino, "fh=%llu flags=0x%x", (unsigned long long)fi->fh, fi->flags);
	fuse_reply_err(req, 0);
	leave();
}

static void p_fsync(fuse_req_t req, fuse_ino_t ino, int datasync, struct fuse_file_info *fi)
{
	enter(OP_FSYNC, req, ino, "datasync=%d fh=%llu", datasync, fi ? (unsigned long long)fi->fh : 0ULL);
	fuse_reply_err(req, 0);
	leave();
}

static void p_opendir(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	pthread_mutex_lock(&lock);
	uint64_t fh = next_fh++;
	pthread_mutex_unlock(&lock);
	enter(OP_OPENDIR, req, ino, "flags=0x%x -> fh=%llu", fi->flags, (unsigned long long)fh);
	fi->fh = fh;
	fuse_reply_open(req, fi);
	leave();
}

static void p_readdir(fuse_req_t req, fuse_ino_t ino, size_t size, off_t off, struct fuse_file_info *fi)
{
	enter(OP_READDIR, req, ino, "size=%zu off=%lld fi=%s fh=%llu", size, (long long)off,
	      fi ? "yes" : "NULL", fi ? (unsigned long long)fi->fh : 0ULL);
	char *buf = calloc(1, size);
	size_t used = 0;
	pthread_mutex_lock(&lock);
	struct node *dir = get(ino);
	if (dir) {
		// Offsets: 1 = ".", 2 = "..", then ino + 2 of each child.
		off_t cur = off;
		struct fuse_darwin_attr a;
		if (cur < 1) {
			fill_attr(dir, &a);
			size_t need = fuse_add_direntry(req, buf + used, size - used, ".", &a, 1);
			if (need > size - used)
				goto full;
			used += need;
			cur = 1;
		}
		if (cur < 2) {
			struct node *p = get(dir->parent) ? get(dir->parent) : dir;
			fill_attr(p, &a);
			size_t need = fuse_add_direntry(req, buf + used, size - used, "..", &a, 2);
			if (need > size - used)
				goto full;
			used += need;
			cur = 2;
		}
		for (fuse_ino_t i = (fuse_ino_t)(cur - 2) + 1; i < next_ino; i++) {
			struct node *n = nodes[i];
			if (!n || !n->linked || n->parent != ino || n->ino == ino)
				continue;
			fill_attr(n, &a);
			size_t need = fuse_add_direntry(req, buf + used, size - used, n->name, &a,
							(off_t)(n->ino + 2));
			if (need > size - used)
				break;
			used += need;
		}
	}
full:
	pthread_mutex_unlock(&lock);
	if (dir)
		fuse_reply_buf(req, buf, used);
	else
		fuse_reply_err(req, ENOENT);
	free(buf);
	leave();
}

static void p_releasedir(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi)
{
	enter(OP_RELEASEDIR, req, ino, "fh=%llu", (unsigned long long)fi->fh);
	fuse_reply_err(req, 0);
	leave();
}

static void p_fsyncdir(fuse_req_t req, fuse_ino_t ino, int datasync, struct fuse_file_info *fi)
{
	enter(OP_FSYNCDIR, req, ino, "datasync=%d fh=%llu", datasync, fi ? (unsigned long long)fi->fh : 0ULL);
	fuse_reply_err(req, 0);
	leave();
}

static void p_statfs(fuse_req_t req, fuse_ino_t ino)
{
	enter(OP_STATFS, req, ino, "");
	struct statfs s;
	memset(&s, 0, sizeof s);
	s.f_bsize = 4096;
	s.f_iosize = 1 << 20;
	s.f_blocks = 1 << 20;
	s.f_bfree = 1 << 19;
	s.f_bavail = 1 << 19;
	s.f_files = MAX_NODES;
	s.f_ffree = MAX_NODES - next_ino;
	fuse_reply_statfs(req, &s);
	leave();
}

static void p_setxattr(fuse_req_t req, fuse_ino_t ino, const char *name, const char *value, size_t size,
		       int flags, uint32_t position)
{
	enter(OP_SETXATTR, req, ino, "name=%s size=%zu value=%s flags=0x%x position=%u", name, size, value ? "non-NULL" : "NULL", flags, position);
	pthread_mutex_lock(&lock);
	int err = 0;
	struct node *n = get(ino);
	if (!n)
		err = ENOENT;
	else {
		struct xattr *x = NULL;
		for (int i = 0; i < n->nxattrs; i++)
			if (strcmp(n->xattrs[i].name, name) == 0)
				x = &n->xattrs[i];
		if (x && (flags & XATTR_CREATE))
			err = EEXIST;
		else if (!x && (flags & XATTR_REPLACE))
			err = ENOATTR;
		else if (!x && n->nxattrs == MAX_XATTRS)
			err = ENOSPC;
		else {
			if (!x) {
				x = &n->xattrs[n->nxattrs++];
				snprintf(x->name, sizeof x->name, "%s", name);
			}
			free(x->value);
			x->value = malloc(size ? size : 1);
			memcpy(x->value, value, size);
			x->size = size;
		}
	}
	pthread_mutex_unlock(&lock);
	fuse_reply_err(req, err);
	leave();
}

static void p_getxattr(fuse_req_t req, fuse_ino_t ino, const char *name, size_t size, uint32_t position)
{
	enter(OP_GETXATTR, req, ino, "name=%s size=%zu position=%u", name, size, position);
	pthread_mutex_lock(&lock);
	struct node *n = get(ino);
	struct xattr *x = NULL;
	char *copy = NULL;
	size_t len = 0;
	if (n)
		for (int i = 0; i < n->nxattrs; i++)
			if (strcmp(n->xattrs[i].name, name) == 0)
				x = &n->xattrs[i];
	if (x) {
		len = x->size;
		copy = malloc(len ? len : 1);
		memcpy(copy, x->value, len);
	}
	pthread_mutex_unlock(&lock);
	if (!x)
		fuse_reply_err(req, ENOATTR);
	else if (size == 0)
		fuse_reply_xattr(req, len);
	else if (size < len)
		fuse_reply_err(req, ERANGE);
	else
		fuse_reply_buf(req, copy, len);
	free(copy);
	leave();
}

static void p_listxattr(fuse_req_t req, fuse_ino_t ino, size_t size)
{
	enter(OP_LISTXATTR, req, ino, "size=%zu", size);
	char buf[MAX_XATTRS * 128];
	size_t len = 0;
	pthread_mutex_lock(&lock);
	struct node *n = get(ino);
	if (n)
		for (int i = 0; i < n->nxattrs; i++) {
			size_t l = strlen(n->xattrs[i].name) + 1;
			memcpy(buf + len, n->xattrs[i].name, l);
			len += l;
		}
	pthread_mutex_unlock(&lock);
	if (!n)
		fuse_reply_err(req, ENOENT);
	else if (size == 0)
		fuse_reply_xattr(req, len);
	else if (size < len)
		fuse_reply_err(req, ERANGE);
	else
		fuse_reply_buf(req, buf, len);
	leave();
}

static void p_removexattr(fuse_req_t req, fuse_ino_t ino, const char *name)
{
	enter(OP_REMOVEXATTR, req, ino, "name=%s", name);
	pthread_mutex_lock(&lock);
	int err = ENOATTR;
	struct node *n = get(ino);
	if (n)
		for (int i = 0; i < n->nxattrs; i++)
			if (strcmp(n->xattrs[i].name, name) == 0) {
				free(n->xattrs[i].value);
				n->xattrs[i] = n->xattrs[--n->nxattrs];
				err = 0;
				break;
			}
	pthread_mutex_unlock(&lock);
	fuse_reply_err(req, err);
	leave();
}

static void p_access(fuse_req_t req, fuse_ino_t ino, int mask)
{
	enter(OP_ACCESS, req, ino, "mask=0x%x", mask);
	int err = getenv("PROBE_ACCESS_ENOSYS") ? ENOSYS : 0;
	if (getenv("PROBE_ACCESS_DENY000")) {
		pthread_mutex_lock(&lock);
		struct node *n = get(ino);
		if (n && (n->mode & 0777) == 0 && mask != 0)
			err = EACCES;
		pthread_mutex_unlock(&lock);
	}
	if (err && !quiet)
		fprintf(stderr, "ACCESS ino=%llu mask=0x%x -> err=%d\n", (unsigned long long)ino, mask, err);
	fuse_reply_err(req, err);
	leave();
}

static void p_getlk(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi, struct flock *lk)
{
	enter(OP_GETLK, req, ino, "type=%d start=%lld len=%lld fh=%llu", lk->l_type, (long long)lk->l_start,
	      (long long)lk->l_len, (unsigned long long)fi->fh);
	fuse_reply_err(req, ENOSYS);
	leave();
}

static void p_setlk(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi, struct flock *lk, int sleep)
{
	enter(OP_SETLK, req, ino, "type=%d start=%lld len=%lld sleep=%d fh=%llu", lk->l_type,
	      (long long)lk->l_start, (long long)lk->l_len, sleep, (unsigned long long)fi->fh);
	fuse_reply_err(req, ENOSYS);
	leave();
}

static void p_flock(fuse_req_t req, fuse_ino_t ino, struct fuse_file_info *fi, int op)
{
	enter(OP_FLOCK, req, ino, "op=0x%x fh=%llu", op, (unsigned long long)fi->fh);
	fuse_reply_err(req, ENOSYS);
	leave();
}

static void p_fallocate(fuse_req_t req, fuse_ino_t ino, int mode, off_t off, off_t len,
			struct fuse_file_info *fi)
{
	enter(OP_FALLOCATE, req, ino, "mode=0x%x off=%lld len=%lld fh=%llu", mode, (long long)off,
	      (long long)len, (unsigned long long)fi->fh);
	fuse_reply_err(req, ENOSYS);
	leave();
}

static struct fuse_lowlevel_ops ops = {
	.init = p_init,
	.destroy = p_destroy,
	.lookup = p_lookup,
	.forget = p_forget,
	.forget_multi = p_forget_multi,
	.getattr = p_getattr,
	.setattr = p_setattr,
	.readlink = p_readlink,
	.mknod = p_mknod,
	.mkdir = p_mkdir,
	.unlink = p_unlink,
	.rmdir = p_rmdir,
	.symlink = p_symlink,
	.rename = p_rename,
	.link = p_link,
	.open = p_open,
	.read = p_read,
	.write = p_write,
	.flush = p_flush,
	.release = p_release,
	.fsync = p_fsync,
	.opendir = p_opendir,
	.readdir = p_readdir,
	.releasedir = p_releasedir,
	.fsyncdir = p_fsyncdir,
	.statfs = p_statfs,
	.setxattr = p_setxattr,
	.getxattr = p_getxattr,
	.listxattr = p_listxattr,
	.removexattr = p_removexattr,
	.access = p_access,
	.create = p_create,
	.getlk = p_getlk,
	.setlk = p_setlk,
	.flock = p_flock,
	.fallocate = p_fallocate,
};

static void summary(void)
{
	fprintf(stderr, "SUMMARY max_inflight=%d distinct_threads=%d\n", atomic_load(&max_inflight), ntids);
	for (int i = 0; i < OP_COUNT; i++)
		if (atomic_load(&counts[i]))
			fprintf(stderr, "SUMMARY count %s=%ld\n", op_names[i], atomic_load(&counts[i]));
}

int main(int argc, char *argv[])
{
	struct fuse_args args = FUSE_ARGS_INIT(argc, argv);
	struct fuse_cmdline_opts opts;
	int ret = 1;

	if (getenv("PROBE_TIMEOUT"))
		timeout = atof(getenv("PROBE_TIMEOUT"));
	if (getenv("PROBE_READ_SLEEP_MS"))
		read_sleep_ms = atoi(getenv("PROBE_READ_SLEEP_MS"));
	quiet = getenv("PROBE_QUIET") != NULL;
	const char *caps = getenv("PROBE_CAPS");
	case_insensitive = caps && strstr(caps, "case_insensitive");

	struct node *root = calloc(1, sizeof *root);
	root->ino = FUSE_ROOT_ID;
	root->parent = FUSE_ROOT_ID;
	root->linked = 1;
	root->mode = S_IFDIR | 0755;
	root->nlink = 2;
	root->uid = getuid();
	root->gid = getgid();
	root->atime = root->mtime = root->ctime = root->btime = now_ts();
	nodes[FUSE_ROOT_ID] = root;
	if (getenv("PROBE_INO_OFFSET"))
		ino_offset = (fuse_ino_t)atoll(getenv("PROBE_INO_OFFSET"));
	int preload = getenv("PROBE_PRELOAD") ? atoi(getenv("PROBE_PRELOAD")) : 0;
	for (int i = 0; i < preload && next_ino < MAX_NODES; i++) {
		struct node *n = calloc(1, sizeof *n);
		n->ino = next_ino++;
		n->parent = FUSE_ROOT_ID;
		snprintf(n->name, sizeof n->name, "p%d", i);
		n->linked = 1;
		n->mode = S_IFREG | 0644;
		n->nlink = 1;
		n->uid = getuid();
		n->gid = getgid();
		n->size = n->cap = getenv("PROBE_PRELOAD_SIZE") ? (size_t)atoll(getenv("PROBE_PRELOAD_SIZE")) : 65536;
		n->data = malloc(n->size);
		memset(n->data, 'a' + i % 26, n->size);
		n->atime = n->mtime = n->ctime = n->btime = now_ts();
		nodes[n->ino] = n;
	}

	if (fuse_parse_cmdline(&args, &opts) != 0)
		return 1;
	if (!opts.mountpoint) {
		fprintf(stderr, "usage: %s [-s] [-o opts] MOUNTPOINT\n", argv[0]);
		return 1;
	}
	fprintf(stderr, "MAIN pid=%d timeout=%.1f caps=%s singlethread=%d\n", getpid(), timeout,
		caps ? caps : "", opts.singlethread);

	if (getenv("PROBE_NO_ACCESS"))
		ops.access = NULL;
	struct fuse_session *se = fuse_session_new(&args, &ops, sizeof ops, NULL);
	if (!se)
		goto out_args;
	if (fuse_set_signal_handlers(se) != 0)
		goto out_session;
	if (fuse_session_mount(se, opts.mountpoint) != 0) {
		fprintf(stderr, "MAIN fuse_session_mount failed\n");
		goto out_signals;
	}
	fprintf(stderr, "MAIN mounted at %s\n", opts.mountpoint);

	if (opts.singlethread) {
		ret = fuse_session_loop(se);
	} else {
		struct fuse_loop_config *cfg = fuse_loop_cfg_create();
		fuse_loop_cfg_set_max_threads(cfg, 16);
		ret = fuse_session_loop_mt(se, cfg);
		fuse_loop_cfg_destroy(cfg);
	}
	fprintf(stderr, "MAIN loop returned %d\n", ret);
	summary();
	fuse_session_unmount(se);
out_signals:
	fuse_remove_signal_handlers(se);
out_session:
	fuse_session_destroy(se);
out_args:
	free(opts.mountpoint);
	fuse_opt_free_args(&args);
	fprintf(stderr, "MAIN exit %d\n", ret ? 1 : 0);
	return ret ? 1 : 0;
}
