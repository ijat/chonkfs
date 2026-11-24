/* r6 spike: the Dokany side of `serve-dokany`, an own shim over dokan.h (roadmap D14). It only
 * translates Dokany's callback types into the plain calls declared in dshim.h; every chonkfs
 * decision lives in Rust (src/glue.rs and the mapping crate). The shape follows serve-winfsp's
 * shim.c so the two columns stay comparable. */
#include <dokan/dokan.h>
#include <sddl.h>
#include <tlhelp32.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "dshim.h"

/* One fixed descriptor for every file (README row S1), the same one the WinFsp column hands out:
 * owner and group Administrators, protected DACL granting SYSTEM, Administrators and Everyone full access. */
#define FIXED_SDDL L"O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;WD)"
#define ALLOCATION_UNIT 4096
#define VOLUME_SERIAL 0x43484f4e /* "CHON", as the WinFsp column */
#define DLL_NAME L"dokan2.dll"

/* <ntdef.h> would clash with <windows.h>; dokan.h includes only the status codes. */
#ifndef NT_SUCCESS
#define NT_SUCCESS(st) (((NTSTATUS)(st)) >= 0)
#endif

struct DShim {
    void *rs;
    DOKAN_HANDLE instance;
    DOKAN_OPTIONS opts;
    DOKAN_OPERATIONS ops;
    WCHAR mountpoint[MAX_PATH];
    PSECURITY_DESCRIPTOR sd;
    ULONG sd_size;
    int case_sensitive;
    int read_only;
    uint32_t max_component;
    HANDLE stop_evt;
    HANDLE ctrl_evt;
};

/* One mount per process: the callbacks reach the shim through this, not through DOKAN_OPTIONS. */
static DShim *g_shim;
static HANDLE g_ctrl_evt;
static int g_trace;
#define T(n, f) do { if (g_trace) fprintf(stderr, "dshim %s ctx=%p tid=%lu\n", n, (void *)(uintptr_t)(f), GetCurrentThreadId()); } while (0)

#define RS() (g_shim->rs)
#define FILE_OF(fi) ((void *)(uintptr_t)(fi)->Context)
/* Every callback after ZwCreateFile works on an open context; none can be 0 unless Dokany is broken. */
#define NEED_FILE(fi) do { if ((fi)->Context == 0) return STATUS_INVALID_HANDLE; } while (0)

static void split_filetime(uint64_t t, FILETIME *out)
{
    out->dwLowDateTime = (DWORD)(t & 0xFFFFFFFFu);
    out->dwHighDateTime = (DWORD)(t >> 32);
}

static uint64_t join_filetime(const FILETIME *t)
{
    return t == NULL ? 0 : ((uint64_t)t->dwHighDateTime << 32) | t->dwLowDateTime;
}

/* ------------------------------------------------------------------ callbacks */

static NTSTATUS DOKAN_CALLBACK cb_ZwCreateFile(LPCWSTR name, PDOKAN_IO_SECURITY_CONTEXT sc, ACCESS_MASK access,
                                               ULONG attrs, ULONG share, ULONG disposition, ULONG options,
                                               PDOKAN_FILE_INFO fi)
{
    void *f = NULL;
    int is_dir = 0;
    NTSTATUS st;
    (void)sc; (void)share; /* the descriptor is fixed (S1); sharing is the driver's */
    st = rd_create(RS(), (const uint16_t *)name, access, attrs, disposition, options, &f, &is_dir);
    T("ZwCreateFile", f);
    if (f != NULL) {
        fi->Context = (ULONG64)(uintptr_t)f;
        fi->IsDirectory = is_dir ? TRUE : FALSE;
    }
    return st;
}

static void DOKAN_CALLBACK cb_Cleanup(LPCWSTR name, PDOKAN_FILE_INFO fi)
{
    T("Cleanup", fi->Context);
    /* Only a delete needs work here. The context stays: a cached or mapped write may still arrive
     * after Cleanup, so the core's release happens in CloseFile. */
    if (fi->DeletePending && fi->Context != 0)
        rd_cleanup(RS(), FILE_OF(fi), (const uint16_t *)name);
}

static void DOKAN_CALLBACK cb_CloseFile(LPCWSTR name, PDOKAN_FILE_INFO fi)
{
    (void)name;
    T("CloseFile", fi->Context);
    if (fi->Context != 0) {
        rd_close(RS(), FILE_OF(fi));
        fi->Context = 0;
    }
}

static NTSTATUS DOKAN_CALLBACK cb_ReadFile(LPCWSTR name, LPVOID buf, DWORD len, LPDWORD done, LONGLONG off,
                                           PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    *done = 0;
    return rd_read(RS(), FILE_OF(fi), buf, (uint64_t)off, len, (uint32_t *)done);
}

static NTSTATUS DOKAN_CALLBACK cb_WriteFile(LPCWSTR name, LPCVOID buf, DWORD len, LPDWORD done, LONGLONG off,
                                            PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    *done = 0;
    return rd_write(RS(), FILE_OF(fi), buf, (uint64_t)off, len, fi->WriteToEndOfFile, fi->PagingIo,
                    (uint32_t *)done);
}

static NTSTATUS DOKAN_CALLBACK cb_FlushFileBuffers(LPCWSTR name, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    T("Flush", fi->Context);
    return rd_flush(RS(), FILE_OF(fi));
}

static NTSTATUS DOKAN_CALLBACK cb_GetFileInformation(LPCWSTR name, LPBY_HANDLE_FILE_INFORMATION out,
                                                     PDOKAN_FILE_INFO fi)
{
    di_info in;
    NTSTATUS st;
    (void)name;
    NEED_FILE(fi);
    st = rd_getinfo(RS(), FILE_OF(fi), &in);
    if (!NT_SUCCESS(st))
        return st;
    memset(out, 0, sizeof *out);
    out->dwFileAttributes = in.attrs;
    split_filetime(in.btime, &out->ftCreationTime);
    split_filetime(in.atime, &out->ftLastAccessTime);
    split_filetime(in.mtime, &out->ftLastWriteTime);
    out->dwVolumeSerialNumber = VOLUME_SERIAL;
    out->nFileSizeHigh = (DWORD)(in.size >> 32);
    out->nFileSizeLow = (DWORD)(in.size & 0xFFFFFFFFu);
    /* NTFS reports 1 for a directory; a file reports the core's link count (README row X1). */
    out->nNumberOfLinks = (in.attrs & FILE_ATTRIBUTE_DIRECTORY) || in.nlink == 0 ? 1 : in.nlink;
    out->nFileIndexHigh = (DWORD)(in.ino >> 32);
    out->nFileIndexLow = (DWORD)(in.ino & 0xFFFFFFFFu);
    return STATUS_SUCCESS;
}

/* The directory listing is read once per FindFiles call; Dokany filters by pattern itself
 * (no FindFilesWithPattern), so a single-name FindFirstFileW lists the whole directory. */
typedef struct {
    PFillFindData fill;
    PDOKAN_FILE_INFO fi;
} FillCtx;

static int32_t fill_entry(void *c, const uint16_t *name, uint32_t units, const di_info *info)
{
    FillCtx *fc = c;
    WIN32_FIND_DATAW fd;
    if (units >= MAX_PATH)
        return STATUS_SUCCESS; /* cFileName holds 259 units; a stored name is at most 255 bytes, so none is left out in practice */
    memset(&fd, 0, sizeof fd);
    fd.dwFileAttributes = info->attrs;
    split_filetime(info->btime, &fd.ftCreationTime);
    split_filetime(info->atime, &fd.ftLastAccessTime);
    split_filetime(info->mtime, &fd.ftLastWriteTime);
    fd.nFileSizeHigh = (DWORD)(info->size >> 32);
    fd.nFileSizeLow = (DWORD)(info->size & 0xFFFFFFFFu);
    memcpy(fd.cFileName, name, units * sizeof(WCHAR));
    fc->fill(&fd, fc->fi);
    return STATUS_SUCCESS;
}

static NTSTATUS DOKAN_CALLBACK cb_FindFiles(LPCWSTR name, PFillFindData fill, PDOKAN_FILE_INFO fi)
{
    FillCtx fc;
    (void)name;
    NEED_FILE(fi);
    T("FindFiles", fi->Context);
    fc.fill = fill;
    fc.fi = fi;
    return rd_readdir(RS(), FILE_OF(fi), fill_entry, &fc);
}

static NTSTATUS DOKAN_CALLBACK cb_SetFileAttributes(LPCWSTR name, DWORD attrs, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    return rd_setattrs(RS(), FILE_OF(fi), attrs);
}

static NTSTATUS DOKAN_CALLBACK cb_SetFileTime(LPCWSTR name, CONST FILETIME *ct, CONST FILETIME *at,
                                              CONST FILETIME *wt, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    /* Dokany passes no ChangeTime; a NULL time is "leave it". */
    return rd_settimes(RS(), FILE_OF(fi), join_filetime(ct), join_filetime(at), join_filetime(wt));
}

static NTSTATUS DOKAN_CALLBACK cb_DeleteFile(LPCWSTR name, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    return rd_delete(RS(), FILE_OF(fi), fi->DeletePending);
}

static NTSTATUS DOKAN_CALLBACK cb_DeleteDirectory(LPCWSTR name, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    return rd_delete(RS(), FILE_OF(fi), fi->DeletePending);
}

static NTSTATUS DOKAN_CALLBACK cb_MoveFile(LPCWSTR name, LPCWSTR newname, BOOL replace, PDOKAN_FILE_INFO fi)
{
    T("MoveFile", fi->Context);
    return rd_rename(RS(), (const uint16_t *)name, (const uint16_t *)newname, replace ? 1 : 0);
}

static NTSTATUS DOKAN_CALLBACK cb_SetEndOfFile(LPCWSTR name, LONGLONG size, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    return rd_setsize(RS(), FILE_OF(fi), (uint64_t)size, 0);
}

static NTSTATUS DOKAN_CALLBACK cb_SetAllocationSize(LPCWSTR name, LONGLONG size, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    return rd_setsize(RS(), FILE_OF(fi), (uint64_t)size, 1);
}

static NTSTATUS DOKAN_CALLBACK cb_GetDiskFreeSpace(PULONGLONG avail, PULONGLONG total, PULONGLONG free_bytes,
                                                   PDOKAN_FILE_INFO fi)
{
    uint64_t t = 0, f = 0;
    NTSTATUS st;
    (void)fi;
    st = rd_volinfo(RS(), &t, &f);
    if (!NT_SUCCESS(st))
        return st;
    *total = t;
    *free_bytes = f;
    *avail = f;
    return STATUS_SUCCESS;
}

static NTSTATUS DOKAN_CALLBACK cb_GetVolumeInformation(LPWSTR label, DWORD label_len, LPDWORD serial,
                                                       LPDWORD max_component, LPDWORD flags, LPWSTR fs_name,
                                                       DWORD fs_name_len, PDOKAN_FILE_INFO fi)
{
    (void)fi;
    wcscpy_s(label, label_len, L"chonkfs");
    *serial = VOLUME_SERIAL;
    *max_component = g_shim->max_component; /* UTF-16 units: read back with GetVolumeInformationW before any test */
    *flags = FILE_CASE_PRESERVED_NAMES | FILE_UNICODE_ON_DISK | (g_shim->case_sensitive ? FILE_CASE_SENSITIVE_SEARCH : 0);
    wcscpy_s(fs_name, fs_name_len, L"chonkfs"); /* the WinFsp column's name; Dokany's samples say NTFS (README) */
    return STATUS_SUCCESS;
}

static NTSTATUS DOKAN_CALLBACK cb_GetFileSecurity(LPCWSTR name, PSECURITY_INFORMATION info, PSECURITY_DESCRIPTOR sd,
                                                  ULONG len, PULONG needed, PDOKAN_FILE_INFO fi)
{
    (void)name; (void)info; (void)fi;
    *needed = g_shim->sd_size;
    if (len < g_shim->sd_size)
        return STATUS_BUFFER_OVERFLOW;
    memcpy(sd, g_shim->sd, g_shim->sd_size);
    return STATUS_SUCCESS;
}

static NTSTATUS DOKAN_CALLBACK cb_SetFileSecurity(LPCWSTR name, PSECURITY_INFORMATION info, PSECURITY_DESCRIPTOR sd,
                                                  ULONG len, PDOKAN_FILE_INFO fi)
{
    /* Succeeds and changes nothing (README row S1), as the WinFsp column. */
    (void)name; (void)info; (void)sd; (void)len; (void)fi;
    return STATUS_SUCCESS;
}

/* ------------------------------------------------------------------ DLL loading (D9) */

/* Loads dokan2.dll by its bare name, but only from System32 (LOAD_LIBRARY_SEARCH_SYSTEM32: neither the
 * application directory nor the current directory nor PATH is searched), then checks the module it got is
 * exactly <system directory>\dokan2.dll and the only one of that name. With the module loaded, the
 * linker's delay-load of the same base name resolves to it. Any miss is an error: no fallback. */
uint32_t ds_load(uint16_t *out, uint32_t cap, uint32_t *count)
{
    WCHAR sys[MAX_PATH], want[MAX_PATH + 16], got[MAX_PATH];
    HMODULE mod;
    HANDLE snap;
    MODULEENTRY32W me;
    uint32_t n = 0;
    UINT len = GetSystemDirectoryW(sys, MAX_PATH);
    if (len == 0 || len >= MAX_PATH)
        return GetLastError() ? GetLastError() : ERROR_INSUFFICIENT_BUFFER;
    swprintf(want, sizeof want / sizeof(WCHAR), L"%ls\\%ls", sys, DLL_NAME);
    mod = LoadLibraryExW(DLL_NAME, NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (mod == NULL)
        return GetLastError();
    if (GetModuleFileNameW(mod, got, MAX_PATH) == 0)
        return GetLastError();
    if (_wcsicmp(got, want) != 0)
        return ERROR_BAD_PATHNAME;
    snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, GetCurrentProcessId());
    if (snap == INVALID_HANDLE_VALUE)
        return GetLastError();
    me.dwSize = sizeof me;
    if (Module32FirstW(snap, &me)) {
        do {
            if (_wcsicmp(me.szModule, DLL_NAME) == 0)
                n++;
        } while (Module32NextW(snap, &me));
    }
    CloseHandle(snap);
    *count = n;
    if (n != 1)
        return ERROR_TOO_MANY_MODULES;
    if (out != NULL && cap > 0)
        wcsncpy_s((wchar_t *)out, cap, got, _TRUNCATE);
    return 0;
}

/* ------------------------------------------------------------------ mount lifecycle */

static BOOL WINAPI console_handler(DWORD type)
{
    switch (type) {
    case CTRL_C_EVENT:
    case CTRL_BREAK_EVENT:
    case CTRL_CLOSE_EVENT:
        SetEvent(g_ctrl_evt);
        return TRUE;
    default:
        return FALSE;
    }
}

const char *ds_code_name(int32_t code)
{
    switch (code) {
    case DOKAN_SUCCESS: return "DOKAN_SUCCESS";
    case DOKAN_ERROR: return "DOKAN_ERROR";
    case DOKAN_DRIVE_LETTER_ERROR: return "DOKAN_DRIVE_LETTER_ERROR";
    case DOKAN_DRIVER_INSTALL_ERROR: return "DOKAN_DRIVER_INSTALL_ERROR";
    case DOKAN_START_ERROR: return "DOKAN_START_ERROR";
    case DOKAN_MOUNT_ERROR: return "DOKAN_MOUNT_ERROR";
    case DOKAN_MOUNT_POINT_ERROR: return "DOKAN_MOUNT_POINT_ERROR";
    case DOKAN_VERSION_ERROR: return "DOKAN_VERSION_ERROR";
    default: return "unknown";
    }
}

static void free_shim(DShim *s)
{
    if (s->stop_evt)
        CloseHandle(s->stop_evt);
    if (s->ctrl_evt)
        CloseHandle(s->ctrl_evt);
    if (s->sd)
        LocalFree(s->sd);
    free(s);
}

int32_t ds_mount(void *rs_ctx, const uint16_t *mountpoint, int form, int case_sensitive, int read_only,
                 uint32_t max_component, uint32_t timeout_ms, const uint16_t *stop_event, DShim **out)
{
    DShim *s;
    int rc;
    size_t n;

    g_trace = getenv("R5_TRACE") != NULL;
    s = calloc(1, sizeof *s);
    if (s == NULL)
        return ERROR_NOT_ENOUGH_MEMORY;
    s->rs = rs_ctx;
    s->case_sensitive = case_sensitive;
    s->read_only = read_only;
    s->max_component = max_component;
    if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(FIXED_SDDL, SDDL_REVISION_1, &s->sd, &s->sd_size)) {
        DWORD e = GetLastError();
        free(s);
        return (int32_t)e;
    }
    s->ctrl_evt = CreateEventW(NULL, TRUE, FALSE, NULL);
    g_ctrl_evt = s->ctrl_evt;
    if (stop_event != NULL) {
        SetLastError(0);
        s->stop_evt = CreateEventW(NULL, TRUE, FALSE, (LPCWSTR)stop_event);
        if (s->stop_evt == NULL || GetLastError() == ERROR_ALREADY_EXISTS) {
            DWORD e = s->stop_evt == NULL ? GetLastError() : ERROR_ALREADY_EXISTS;
            free_shim(s);
            return (int32_t)e;
        }
    }

    /* A drive letter ("X:") is handed to Dokany as "X:\", the form its header documents; a directory as is. */
    n = wcslen((const wchar_t *)mountpoint);
    if (n == 2 && ((const wchar_t *)mountpoint)[1] == L':')
        swprintf(s->mountpoint, MAX_PATH, L"%lc:\\", ((const wchar_t *)mountpoint)[0]);
    else
        wcsncpy_s(s->mountpoint, MAX_PATH, (const wchar_t *)mountpoint, _TRUNCATE);

    memset(&s->opts, 0, sizeof s->opts);
    s->opts.Version = DOKAN_VERSION;
    s->opts.SingleThread = FALSE;
    s->opts.Options = (case_sensitive ? DOKAN_OPTION_CASE_SENSITIVE : 0) |
                      (read_only ? DOKAN_OPTION_WRITE_PROTECT : 0) |
                      (form == DS_FORM_MM ? DOKAN_OPTION_MOUNT_MANAGER : 0) |
                      (form == DS_FORM_SESSION ? DOKAN_OPTION_CURRENT_SESSION : 0) |
                      (g_trace ? DOKAN_OPTION_DEBUG | DOKAN_OPTION_STDERR : 0);
    s->opts.MountPoint = s->mountpoint;
    s->opts.Timeout = timeout_ms; /* 0: Dokany's default, 15 s */
    s->opts.AllocationUnitSize = ALLOCATION_UNIT;
    s->opts.SectorSize = ALLOCATION_UNIT;

    memset(&s->ops, 0, sizeof s->ops);
    s->ops.ZwCreateFile = cb_ZwCreateFile;
    s->ops.Cleanup = cb_Cleanup;
    s->ops.CloseFile = cb_CloseFile;
    s->ops.ReadFile = cb_ReadFile;
    s->ops.WriteFile = cb_WriteFile;
    s->ops.FlushFileBuffers = cb_FlushFileBuffers;
    s->ops.GetFileInformation = cb_GetFileInformation;
    s->ops.FindFiles = cb_FindFiles;
    s->ops.SetFileAttributes = cb_SetFileAttributes;
    s->ops.SetFileTime = cb_SetFileTime;
    s->ops.DeleteFile = cb_DeleteFile;
    s->ops.DeleteDirectory = cb_DeleteDirectory;
    s->ops.MoveFile = cb_MoveFile;
    s->ops.SetEndOfFile = cb_SetEndOfFile;
    s->ops.SetAllocationSize = cb_SetAllocationSize;
    s->ops.GetDiskFreeSpace = cb_GetDiskFreeSpace;
    s->ops.GetVolumeInformation = cb_GetVolumeInformation;
    s->ops.GetFileSecurity = cb_GetFileSecurity;
    s->ops.SetFileSecurity = cb_SetFileSecurity;
    /* LockFile/UnlockFile (no FILELOCK_USER_MODE), FindStreams (no ALT_STREAM), FindFilesWithPattern, Mounted,
     * Unmounted: left out on purpose. */

    g_shim = s;
    DokanInit();
    rc = DokanCreateFileSystem(&s->opts, &s->ops, &s->instance);
    if (rc != DOKAN_SUCCESS) {
        DokanShutdown();
        g_shim = NULL;
        free_shim(s);
        return rc;
    }
    SetConsoleCtrlHandler(console_handler, TRUE);
    *out = s;
    return 0;
}

int32_t ds_wait(DShim *s)
{
    HANDLE h[2];
    DWORD n = 0;
    h[n++] = s->ctrl_evt;
    if (s->stop_evt != NULL)
        h[n++] = s->stop_evt;
    for (;;) {
        DWORD r = WaitForMultipleObjects(n, h, FALSE, 100);
        if (r == WAIT_OBJECT_0)
            return 2;
        if (n == 2 && r == WAIT_OBJECT_0 + 1)
            return 1;
        if (r == WAIT_FAILED)
            return -(int32_t)GetLastError();
        /* Timed out: the volume may have been removed from outside (dokanctl /u, Explorer eject). */
        if (DokanWaitForFileSystemClosed(s->instance, 0) == WAIT_OBJECT_0)
            return 3;
    }
}

void ds_stop(DShim *s)
{
    DokanCloseHandle(s->instance);
    DokanShutdown();
    SetConsoleCtrlHandler(console_handler, FALSE);
    g_shim = NULL;
    free_shim(s);
}
