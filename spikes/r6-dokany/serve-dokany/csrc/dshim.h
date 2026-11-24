/* The seam between the Dokany C shim (dshim.c) and the Rust mapping (src/glue.rs).
 * Plain integers and UTF-16 pointers only: Dokany's structs stay in C. */
#pragma once
#include <stdint.h>

/* One file's metadata, times already as FILETIME (100 ns since 1601). Same fields as the WinFsp
 * shim's sh_info and mapping::FileInfo. */
typedef struct {
    uint64_t ino;
    uint32_t attrs;
    uint32_t nlink;
    uint64_t size;
    uint64_t alloc;
    uint64_t btime, atime, mtime, ctime;
} di_info;

/* Called by Rust's rd_readdir for each entry; a negative return stops it. */
typedef int32_t (*di_add_fn)(void *add_ctx, const uint16_t *name, uint32_t name_units,
                             const di_info *info);

/* ---- implemented in Rust (glue.rs): `ctx` is the Rust mapper, `file` its open-file box ---- */

/* All of ZwCreateFile's decisions (dispositions, directory flags, delete on close). `*pfile` is set
 * exactly when the returned status makes Dokany keep the open: STATUS_SUCCESS, or
 * STATUS_OBJECT_NAME_COLLISION for an OPEN_IF / OVERWRITE_IF / SUPERSEDE that opened an existing file.
 * `*is_dir` tells Dokany whether the open object is a directory. */
int32_t rd_create(void *ctx, const uint16_t *path, uint32_t access, uint32_t attrs,
                  uint32_t disposition, uint32_t options, void **pfile, int *is_dir);
/* Only called with DeletePending set: removes the name the handle was opened by. */
void rd_cleanup(void *ctx, void *file, const uint16_t *path);
void rd_close(void *ctx, void *file);
int32_t rd_read(void *ctx, void *file, void *buf, uint64_t offset, uint32_t len, uint32_t *done);
int32_t rd_write(void *ctx, void *file, const void *buf, uint64_t offset, uint32_t len,
                 int to_end, int paging, uint32_t *done);
int32_t rd_flush(void *ctx, void *file);
int32_t rd_getinfo(void *ctx, void *file, di_info *info);
/* A zero time is "leave it". */
int32_t rd_setattrs(void *ctx, void *file, uint32_t attrs);
int32_t rd_settimes(void *ctx, void *file, uint64_t btime, uint64_t atime, uint64_t mtime);
int32_t rd_setsize(void *ctx, void *file, uint64_t size, int set_alloc);
/* DeleteFile / DeleteDirectory: `pending` is DokanFileInfo->DeletePending. Only checks. */
int32_t rd_delete(void *ctx, void *file, int pending);
int32_t rd_rename(void *ctx, const uint16_t *path, const uint16_t *newpath, int replace);
int32_t rd_readdir(void *ctx, void *file, di_add_fn add, void *add_ctx);
int32_t rd_volinfo(void *ctx, uint64_t *total, uint64_t *free_bytes);

/* ---- implemented in C (dshim.c), called by Rust ---- */

/* D9: loads dokan2.dll from System32 only (LOAD_LIBRARY_SEARCH_SYSTEM32) and checks that the
 * loaded module is <GetSystemDirectoryW>\dokan2.dll and the only module of that name. Returns 0, else a
 * Win32 error code; fails closed. `out` receives the loaded module's path, `*count` the number of
 * modules named dokan2.dll. */
uint32_t ds_load(uint16_t *out, uint32_t cap, uint32_t *count);

/* How the volume is mounted (--mount-form). */
enum { DS_FORM_LETTER = 0, DS_FORM_MM = 1, DS_FORM_SESSION = 2, DS_FORM_DIR = 3 };

typedef struct DShim DShim;
/* DokanInit, then DokanCreateFileSystem (returns at once, unlike DokanMain). `max_component` is
 * advertised as MaximumComponentLength, a count of UTF-16 units. `timeout_ms` 0 = Dokany's default (15 s).
 * `stop_event` (UTF-16, may be NULL) names the event ds_wait also waits on. Returns 0 on success
 * (`*out` set); a negative DOKAN_* code from Dokany; or a positive Win32 error from the shim's own setup. */
int32_t ds_mount(void *rs_ctx, const uint16_t *mountpoint, int form, int case_sensitive, int read_only,
                 uint32_t max_component, uint32_t timeout_ms, const uint16_t *stop_event, DShim **out);
/* Blocks until the stop event is set, Ctrl+C / Ctrl+Break / close arrives, or the volume was removed from
 * outside: 1 = event, 2 = console, 3 = unmounted, negative = error. Never blocks beyond 100 ms in one wait. */
int32_t ds_wait(DShim *s);
/* DokanCloseHandle (unmounts and waits for Dokany's threads), then DokanShutdown. */
void ds_stop(DShim *s);
/* The name of a DOKAN_* mount code, for the log. */
const char *ds_code_name(int32_t code);
