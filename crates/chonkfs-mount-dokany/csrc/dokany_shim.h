/* The seam between the Dokany C shim (dokany_shim.c) and the Rust glue (src/glue.rs, src/ffi.rs).
 * Plain integers, UTF-16 pointers and one plain struct only: Dokany's own types stay in C.
 * Every chonkfs decision but the requester check (D5) lives in Rust. */
#pragma once
#include <stdint.h>

/* One file's metadata, times already as FILETIME (100 ns since 1601). The fields of
 * mapping::FileInfo; Rust's ffi::Info has the same layout. */
typedef struct {
    uint64_t ino;
    uint32_t attrs;
    uint32_t nlink;
    uint64_t size;
    uint64_t alloc;
    uint64_t btime, atime, mtime, ctime;
} cds_info;

/* Called by cd_readdir once per entry; a negative return stops the listing with that status. */
typedef int32_t (*cds_add_fn)(void *add_ctx, const uint16_t *name, uint32_t name_units,
                              const cds_info *info);

/* ---- implemented in Rust (glue.rs) -------------------------------------------------------------
 * `ctx` is the Rust mapper given to cds_mount; `handle` the id cd_create returned (never 0); paths
 * are NUL-terminated UTF-16; `pid` is the requesting process. Each returns an NTSTATUS. */

/* All of ZwCreateFile's decisions. `*handle` is set (non-zero) exactly when the returned status
 * keeps the open: STATUS_SUCCESS, or STATUS_OBJECT_NAME_COLLISION for an OPEN_IF / OVERWRITE_IF /
 * SUPERSEDE that opened an existing object. `*is_dir` says whether it is a directory. */
int32_t cd_create(void *ctx, const uint16_t *path, uint32_t access, uint32_t attrs,
                  uint32_t disposition, uint32_t options, uint32_t pid, uint64_t *handle,
                  int32_t *is_dir);
/* Only called with DeletePending set: removes the name the handle is now at. */
void cd_cleanup_delete(void *ctx, uint64_t handle, const uint16_t *path, uint32_t pid);
void cd_close(void *ctx, uint64_t handle);
int32_t cd_read(void *ctx, uint64_t handle, void *buf, uint64_t offset, uint32_t len,
                uint32_t *done);
int32_t cd_write(void *ctx, uint64_t handle, const void *buf, uint64_t offset, uint32_t len,
                 int32_t to_end, int32_t paging, uint32_t *done);
int32_t cd_flush(void *ctx, uint64_t handle);
int32_t cd_getinfo(void *ctx, uint64_t handle, cds_info *info);
/* 0 attributes is "leave them". */
int32_t cd_setattrs(void *ctx, uint64_t handle, uint32_t attrs, uint32_t pid);
/* A zero time is "leave it". */
int32_t cd_settimes(void *ctx, uint64_t handle, uint64_t btime, uint64_t atime, uint64_t mtime,
                    uint32_t pid);
int32_t cd_setsize(void *ctx, uint64_t handle, uint64_t size, int32_t set_alloc, uint32_t pid);
/* DeleteFile / DeleteDirectory: only the check; `pending` is DeletePending. */
int32_t cd_delete(void *ctx, uint64_t handle, int32_t pending);
int32_t cd_rename(void *ctx, const uint16_t *path, const uint16_t *newpath, int32_t replace,
                  uint32_t pid);
int32_t cd_readdir(void *ctx, uint64_t handle, cds_add_fn add, void *add_ctx);
int32_t cd_volinfo(void *ctx, uint64_t *total, uint64_t *free_bytes);

/* ---- implemented in C (dokany_shim.c), called by Rust ------------------------------------------ */

/* Where cds_load stopped. */
enum {
    CDS_LOAD_OK = 0,
    CDS_LOAD_SYSTEM_DIR = 1,   /* GetSystemDirectoryW failed */
    CDS_LOAD_LIBRARY = 2,      /* LoadLibraryExW(dokan2.dll, System32 only) failed */
    CDS_LOAD_MODULE_PATH = 3,  /* GetModuleFileNameW failed */
    CDS_LOAD_WRONG_PATH = 4,   /* the module is not <system directory>\dokan2.dll */
    CDS_LOAD_SNAPSHOT = 5,     /* the module list could not be read */
    CDS_LOAD_MODULE_COUNT = 6, /* not exactly one module named dokan2.dll */
    CDS_LOAD_SYMBOL = 7        /* a function is missing (its name in `symbol`) */
};

typedef struct {
    uint32_t stage;          /* CDS_LOAD_* */
    uint32_t error;          /* the Win32 error of that stage, 0 if none */
    uint32_t modules;        /* modules named dokan2.dll (stages >= CDS_LOAD_MODULE_COUNT) */
    uint32_t version;        /* DokanVersion(), when loaded */
    uint32_t driver_version; /* DokanDriverVersion(), when loaded */
    uint16_t path[520];      /* the loaded module's path, NUL-terminated (stages >= WRONG_PATH) */
    char symbol[48];         /* the missing function (CDS_LOAD_SYMBOL), NUL-terminated */
} cds_load_result;

/* D2: loads dokan2.dll from System32 only (LOAD_LIBRARY_SEARCH_SYSTEM32), checks that the module
 * is <GetSystemDirectoryW>\dokan2.dll and the only module of that name, and resolves every Dokany
 * function this shim calls with GetProcAddress. Returns `out->stage` (0 = loaded). No other call
 * of this header touches Dokany before it succeeded. Not thread-safe: Rust calls it once per
 * process (a OnceLock). */
uint32_t cds_load(cds_load_result *out);

typedef struct cds_session cds_session;

/* Mounts on drive `letter` (ASCII 'A'..'Z'): Dokany gets "<letter>:\" and the shim's constant
 * options (D4, D12); nothing else from the caller reaches DOKAN_OPTIONS. Reads this process's
 * user SID for the requester check (D5). DokanInit runs once per process, before the first
 * mount. Returns 0 (`*out` set), a negative DOKAN_* code from DokanCreateFileSystem, or a
 * positive Win32 error from the shim's own setup. */
int32_t cds_mount(void *ctx, uint16_t letter, int32_t case_sensitive, int32_t read_only,
                  cds_session **out);
/* 1 once Dokany reports the volume closed (removed from outside), else 0. Never waits. */
int32_t cds_closed(cds_session *s);
/* DokanCloseHandle (unmounts if still mounted and waits for Dokany's threads), then frees the
 * session. No callback runs after it returned. */
void cds_unmount(cds_session *s);
/* DokanRemoveMountPoint("<letter>:\"): 1 removed, 0 not (no Dokany volume there, or refused),
 * -1 nothing loaded or not a letter. Touches no file system. */
int32_t cds_remove_mount_point(uint16_t letter);
/* The name of a DOKAN_* mount result, for messages. */
const char *cds_mount_code_name(int32_t code);

/* The console control handler (Ctrl+C, Ctrl+Break, closing the console): attach registers it (once)
 * and clears the flag; release unregisters it and lets a waiting close end the process. Release
 * runs only once the process has closed the image, not at the stop. */
void cds_console_attach(void);
void cds_console_release(void);
/* 1 once a console event asked to stop since attach. */
int32_t cds_console_requested(void);

/* Test hook for the requester decision (D5): the same function ZwCreateFile uses, on two SIDs
 * in string form ("S-1-5-18"). 1 allowed, 0 denied, -1 a SID that does not parse. */
int32_t cds_requester_decision_for_test(const uint16_t *requester, const uint16_t *owner);

/* Test hook for the token half of D5: builds a token of `kind` from this process's own token (so
 * its user is the owner) and returns the whole decision on it: 1 allowed, 0 denied, -1 the token
 * could not be built. */
enum {
    CDS_TOKEN_PRIMARY = 0,
    CDS_TOKEN_IMPERSONATION = 1,
    CDS_TOKEN_IMPERSONATION_DELEGATION = 2,
    CDS_TOKEN_IDENTIFICATION = 3,
    CDS_TOKEN_ANONYMOUS = 4,
    CDS_TOKEN_RESTRICTED = 5,
    CDS_TOKEN_WRITE_RESTRICTED = 6,
    CDS_TOKEN_MEDIUM = 7,
    CDS_TOKEN_LOW = 8,
    CDS_TOKEN_UNTRUSTED = 9
};
int32_t cds_token_decision_for_test(int32_t kind);
