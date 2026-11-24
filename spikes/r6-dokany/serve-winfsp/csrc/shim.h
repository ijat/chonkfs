/* The seam between the WinFsp C shim (shim.c) and the Rust mapping (src/glue.rs).
 * Plain integers and UTF-16 pointers only: WinFsp's structs stay in C. */
#pragma once
#include <stdint.h>

/* One file's metadata, times already as FILETIME (100 ns since 1601). */
typedef struct {
    uint64_t ino;
    uint32_t attrs;
    uint32_t nlink;
    uint64_t size;
    uint64_t alloc;
    uint64_t btime, atime, mtime, ctime;
} sh_info;

/* Called by Rust's rs_readdir for each entry; a negative return stops it. */
typedef int32_t (*sh_add_fn)(void *add_ctx, const uint16_t *name, uint32_t name_units,
                             const sh_info *info);

/* ---- implemented in Rust (glue.rs): `ctx` is the Rust mapper, `file` its open-file box ---- */
int32_t rs_volinfo(void *ctx, uint64_t *total, uint64_t *free_bytes);
int32_t rs_stat(void *ctx, const uint16_t *path, uint32_t *attrs);
int32_t rs_open(void *ctx, const uint16_t *path, uint32_t create_options, uint32_t granted,
                void **pfile, sh_info *info);
int32_t rs_create(void *ctx, const uint16_t *path, uint32_t create_options, uint32_t attrs,
                  void **pfile, sh_info *info);
int32_t rs_overwrite(void *ctx, void *file, uint32_t attrs, int replace, sh_info *info);
void rs_cleanup(void *ctx, void *file, const uint16_t *path, uint32_t flags);
void rs_close(void *ctx, void *file);
int32_t rs_read(void *ctx, void *file, void *buf, uint64_t offset, uint32_t len, uint32_t *done);
int32_t rs_write(void *ctx, void *file, const void *buf, uint64_t offset, uint32_t len,
                 int to_end, int constrained, uint32_t *done, sh_info *info);
int32_t rs_flush(void *ctx, void *file /* NULL: whole volume */, sh_info *info);
int32_t rs_getinfo(void *ctx, void *file, sh_info *info);
int32_t rs_setbasic(void *ctx, void *file, uint32_t attrs, uint64_t btime, uint64_t atime, uint64_t mtime,
                    uint64_t ctime, sh_info *info);
int32_t rs_setsize(void *ctx, void *file, uint64_t size, int set_alloc, sh_info *info);
int32_t rs_candelete(void *ctx, void *file);
int32_t rs_rename(void *ctx, void *file, const uint16_t *path, const uint16_t *newpath,
                  int replace);
int32_t rs_readdir(void *ctx, void *file, sh_add_fn add, void *add_ctx);
/* Stored spelling (D4, v2 on a case-insensitive volume): writes the path as the volume stores it into
 * `out` (room for `cap_units` UTF-16 units, no terminating zero) and sets *units. Returns 1 when
 * written; 0 when the layer's own answer stands (v1, case-sensitive, another length, no room, error). */
int32_t rs_normalized(void *ctx, const uint16_t *path, uint16_t *out, uint32_t cap_units,
                      uint32_t *units);

/* ---- implemented in C (shim.c), called by Rust ---- */

/* D4: loads <InstallDir>bin\winfsp-x64.dll by full path; `subkey` is the HKLM key (64-bit view)
 * holding InstallDir, NULL for the default. Returns 0, else a Win32 error code; fails closed.
 * `out` receives the loaded module's path. */
uint32_t sh_load(const uint16_t *subkey, uint16_t *out, uint32_t cap);
/* Path of the winfsp-x64.dll module the process has (by base name), and how many modules of
 * that name are loaded; 0 if none. */
uint32_t sh_module(uint16_t *out, uint32_t cap, uint32_t *count);

typedef struct Shim Shim;
/* Creates the file system, sets the mount point (NULL: first free letter), starts the
 * dispatcher. Returns an NTSTATUS; `*out` is set on success. `max_component` is advertised as
 * MaxComponentLength, a count of UTF-16 units (the driver counts units, not bytes). `stop_event`
 * (UTF-16, may be NULL) names the event sh_wait also waits on. */
int32_t sh_mount(void *rs_ctx, const uint16_t *mountpoint, int case_sensitive, int read_only,
                 uint32_t max_component, const uint16_t *stop_event, Shim **out);
/* The mount point WinFsp ended up with, UTF-16 (for the log). */
void sh_mountpoint(Shim *s, uint16_t *out, uint32_t cap);
/* Blocks until the stop event is set or Ctrl+C / Ctrl+Break / close arrives:
 * 1 = event, 2 = console, negative = error. */
int32_t sh_wait(Shim *s);
/* StopDispatcher, then Delete. */
void sh_stop(Shim *s);
