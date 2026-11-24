/* r6 spike: the WinFsp side of `serve-winfsp` (r5's shim; step 3 adds the advertised name length
 * and the normalized name on Open). It only
 * translates WinFsp's callback types into the plain calls declared in shim.h; every chonkfs
 * decision lives in Rust (src/glue.rs and the mapping crate). */
#include <winfsp/winfsp.h>
#include <sddl.h>
#include <tlhelp32.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "shim.h"

/* One fixed descriptor for every file (README row S1): owner and group Administrators,
 * protected DACL granting SYSTEM, Administrators and Everyone full access. Same as memfs's. */
#define FIXED_SDDL L"O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;WD)"
#define ALLOCATION_UNIT 4096
#define DEFAULT_KEY L"SOFTWARE\\WOW6432Node\\WinFsp"
#define DLL_NAME L"winfsp-x64.dll"

struct Shim {
    FSP_FILE_SYSTEM *fs;
    void *rs;
    PSECURITY_DESCRIPTOR sd;
    ULONG sd_size;
    HANDLE stop_evt;
    HANDLE ctrl_evt;
};

/* WinFsp's FileContext: Rust's open-file box plus the directory buffer WinFsp fills. */
typedef struct {
    void *rs;
    PVOID dirbuf;
} File;

static HANDLE g_ctrl_evt;
static int g_trace;
#define T(n, c) do { if (g_trace) fprintf(stderr, "shim %s ctx=%p tid=%lu\n", n, (void *)(c), GetCurrentThreadId()); } while (0)

#define RS(fs) (((Shim *)(fs)->UserContext)->rs)
#define FILE_RS(f) ((f) ? ((File *)(f))->rs : NULL)

static void fill_file_info(const sh_info *in, FSP_FSCTL_FILE_INFO *out)
{
    memset(out, 0, sizeof *out);
    out->FileAttributes = in->attrs;
    out->AllocationSize = in->alloc;
    out->FileSize = in->size;
    out->CreationTime = in->btime;
    out->LastAccessTime = in->atime;
    out->LastWriteTime = in->mtime;
    out->ChangeTime = in->ctime;
    out->IndexNumber = in->ino;
    out->HardLinks = 0; /* "unimplemented: set to 0" (fsctl.h) */
}

/* ------------------------------------------------------------------ callbacks */

static NTSTATUS cb_GetVolumeInfo(FSP_FILE_SYSTEM *fs, FSP_FSCTL_VOLUME_INFO *vi)
{
    uint64_t total = 0, free_bytes = 0;
    NTSTATUS st = rs_volinfo(RS(fs), &total, &free_bytes);
    if (!NT_SUCCESS(st))
        return st;
    vi->TotalSize = total;
    vi->FreeSize = free_bytes;
    vi->VolumeLabelLength = sizeof L"chonkfs" - sizeof(WCHAR);
    memcpy(vi->VolumeLabel, L"chonkfs", vi->VolumeLabelLength);
    return STATUS_SUCCESS;
}

static NTSTATUS copy_sd(const Shim *s, PSECURITY_DESCRIPTOR sd, SIZE_T *psize)
{
    if (psize == NULL)
        return STATUS_SUCCESS;
    if (s->sd_size > *psize) {
        *psize = s->sd_size;
        return STATUS_BUFFER_OVERFLOW;
    }
    *psize = s->sd_size;
    if (sd != NULL)
        memcpy(sd, s->sd, s->sd_size);
    return STATUS_SUCCESS;
}

static NTSTATUS cb_GetSecurityByName(FSP_FILE_SYSTEM *fs, PWSTR name, PUINT32 pattrs,
                                     PSECURITY_DESCRIPTOR sd, SIZE_T *psize)
{
    uint32_t attrs = 0;
    NTSTATUS st = rs_stat(RS(fs), name, &attrs);
    if (!NT_SUCCESS(st))
        return st;
    if (pattrs != NULL)
        *pattrs = attrs;
    return copy_sd((Shim *)fs->UserContext, sd, psize);
}


static NTSTATUS wrap_file(void *rsfile, PVOID *pctx)
{
    File *f = calloc(1, sizeof *f);
    if (f == NULL)
        return STATUS_INSUFFICIENT_RESOURCES;
    f->rs = rsfile;
    *pctx = f;
    if (g_trace)
        fprintf(stderr, "shim wrap File=%p rs=%p\n", (void *)f, rsfile);
    return STATUS_SUCCESS;
}

/* v2 (D4): on a case-insensitive volume, hands WinFsp the spelling the volume stores (memfs's
 * MEMFS_NAME_NORMALIZATION). `fi` is the head of an FSP_FSCTL_OPEN_FILE_INFO whose
 * NormalizedNameSize arrives as the room in bytes; left untouched it means "no normalized name".
 * The driver only sends back up to FSP_FSCTL_TRANSACT_PATH_SIZEMAX bytes. */
static void set_normalized(FSP_FILE_SYSTEM *fs, PWSTR name, FSP_FSCTL_FILE_INFO *fi)
{
    FSP_FSCTL_OPEN_FILE_INFO *oi = FspFileSystemGetOpenFileInfo(fi);
    uint32_t cap = (uint32_t)(oi->NormalizedNameSize / sizeof(WCHAR));
    uint32_t units = 0;
    if (cap > FSP_FSCTL_TRANSACT_PATH_SIZEMAX / sizeof(WCHAR))
        cap = FSP_FSCTL_TRANSACT_PATH_SIZEMAX / sizeof(WCHAR);
    if (oi->NormalizedName != NULL &&
        rs_normalized(RS(fs), name, (uint16_t *)oi->NormalizedName, cap, &units) == 1)
        oi->NormalizedNameSize = (UINT16)(units * sizeof(WCHAR));
}

static NTSTATUS cb_Create(FSP_FILE_SYSTEM *fs, PWSTR name, UINT32 options, UINT32 granted,
                          UINT32 attrs, PSECURITY_DESCRIPTOR sd, UINT64 alloc, PVOID *pctx,
                          FSP_FSCTL_FILE_INFO *fi)
{
    void *rsfile = NULL;
    sh_info info;
    NTSTATUS st;
    (void)granted; (void)sd; (void)alloc; /* the descriptor is fixed (S1); allocation is advisory */
    st = rs_create(RS(fs), name, options, attrs, &rsfile, &info);
    if (!NT_SUCCESS(st))
        return st;
    st = wrap_file(rsfile, pctx);
    if (!NT_SUCCESS(st)) {
        rs_close(RS(fs), rsfile);
        return st;
    }
    fill_file_info(&info, fi);
    /* Without a normalized name the driver upper-cases a case-insensitive volume's file name
     * (create.c "handle normalized names"), so a new file would report \FILE0 for file0. */
    set_normalized(fs, name, fi);
    return STATUS_SUCCESS;
}

static NTSTATUS cb_Open(FSP_FILE_SYSTEM *fs, PWSTR name, UINT32 options, UINT32 granted,
                        PVOID *pctx, FSP_FSCTL_FILE_INFO *fi)
{
    void *rsfile = NULL;
    sh_info info;
    NTSTATUS st = rs_open(RS(fs), name, options, granted, &rsfile, &info);
    if (!NT_SUCCESS(st))
        return st;
    st = wrap_file(rsfile, pctx);
    if (!NT_SUCCESS(st)) {
        rs_close(RS(fs), rsfile);
        return st;
    }
    fill_file_info(&info, fi);
    set_normalized(fs, name, fi);
    return STATUS_SUCCESS;
}

static NTSTATUS cb_Overwrite(FSP_FILE_SYSTEM *fs, PVOID ctx, UINT32 attrs, BOOLEAN replace,
                             UINT64 alloc, FSP_FSCTL_FILE_INFO *fi)
{
    T("Overwrite", ctx);
    sh_info info;
    NTSTATUS st;
    (void)alloc;
    st = rs_overwrite(RS(fs), FILE_RS(ctx), attrs, replace, &info);
    if (NT_SUCCESS(st))
        fill_file_info(&info, fi);
    return st;
}

static VOID cb_Cleanup(FSP_FILE_SYSTEM *fs, PVOID ctx, PWSTR name, ULONG flags)
{
    T("Cleanup", ctx);
    /* Times and the archive bit are the core's business (PostCleanupWhenModifiedOnly means
     * flags is never 0, but only a delete needs work here). */
    if (flags & FspCleanupDelete)
        rs_cleanup(RS(fs), FILE_RS(ctx), name, flags);
}

static VOID cb_Close(FSP_FILE_SYSTEM *fs, PVOID ctx)
{
    File *f = ctx;
    if (g_trace)
        fprintf(stderr, "shim close File=%p rs=%p\n", (void *)f, f->rs);
    rs_close(RS(fs), f->rs);
    FspFileSystemDeleteDirectoryBuffer(&f->dirbuf);
    free(f);
}

static NTSTATUS cb_Read(FSP_FILE_SYSTEM *fs, PVOID ctx, PVOID buf, UINT64 off, ULONG len,
                        PULONG pdone)
{
    T("Read", ctx);
    return rs_read(RS(fs), FILE_RS(ctx), buf, off, len, pdone);
}

static NTSTATUS cb_Write(FSP_FILE_SYSTEM *fs, PVOID ctx, PVOID buf, UINT64 off, ULONG len,
                         BOOLEAN to_end, BOOLEAN constrained, PULONG pdone,
                         FSP_FSCTL_FILE_INFO *fi)
{
    T("Write", ctx);
    sh_info info;
    NTSTATUS st = rs_write(RS(fs), FILE_RS(ctx), buf, off, len, to_end, constrained, pdone, &info);
    if (NT_SUCCESS(st))
        fill_file_info(&info, fi);
    return st;
}

static NTSTATUS cb_Flush(FSP_FILE_SYSTEM *fs, PVOID ctx, FSP_FSCTL_FILE_INFO *fi)
{
    T("Flush", ctx);
    sh_info info;
    NTSTATUS st = rs_flush(RS(fs), FILE_RS(ctx), &info);
    if (NT_SUCCESS(st) && ctx != NULL)
        fill_file_info(&info, fi);
    return st;
}

static NTSTATUS cb_GetFileInfo(FSP_FILE_SYSTEM *fs, PVOID ctx, FSP_FSCTL_FILE_INFO *fi)
{
    T("GetFileInfo", ctx);
    sh_info info;
    NTSTATUS st = rs_getinfo(RS(fs), FILE_RS(ctx), &info);
    if (NT_SUCCESS(st))
        fill_file_info(&info, fi);
    return st;
}

static NTSTATUS cb_SetBasicInfo(FSP_FILE_SYSTEM *fs, PVOID ctx, UINT32 attrs, UINT64 ctime_,
                                UINT64 atime, UINT64 mtime, UINT64 chtime,
                                FSP_FSCTL_FILE_INFO *fi)
{
    T("SetBasicInfo", ctx);
    sh_info info;
    NTSTATUS st;
    st = rs_setbasic(RS(fs), FILE_RS(ctx), attrs, ctime_, atime, mtime, chtime, &info);
    if (NT_SUCCESS(st))
        fill_file_info(&info, fi);
    return st;
}

static NTSTATUS cb_SetFileSize(FSP_FILE_SYSTEM *fs, PVOID ctx, UINT64 size, BOOLEAN set_alloc,
                               FSP_FSCTL_FILE_INFO *fi)
{
    T("SetFileSize", ctx);
    sh_info info;
    NTSTATUS st = rs_setsize(RS(fs), FILE_RS(ctx), size, set_alloc, &info);
    if (NT_SUCCESS(st))
        fill_file_info(&info, fi);
    return st;
}

static NTSTATUS cb_CanDelete(FSP_FILE_SYSTEM *fs, PVOID ctx, PWSTR name)
{
    T("CanDelete", ctx);
    (void)name;
    return rs_candelete(RS(fs), FILE_RS(ctx));
}

static NTSTATUS cb_Rename(FSP_FILE_SYSTEM *fs, PVOID ctx, PWSTR name, PWSTR newname,
                          BOOLEAN replace)
{
    T("Rename", ctx);
    return rs_rename(RS(fs), FILE_RS(ctx), name, newname, replace);
}

static NTSTATUS cb_GetSecurity(FSP_FILE_SYSTEM *fs, PVOID ctx, PSECURITY_DESCRIPTOR sd,
                               SIZE_T *psize)
{
    (void)ctx;
    return copy_sd((Shim *)fs->UserContext, sd, psize);
}

static NTSTATUS cb_SetSecurity(FSP_FILE_SYSTEM *fs, PVOID ctx, SECURITY_INFORMATION info,
                               PSECURITY_DESCRIPTOR mod)
{
    /* Succeeds and changes nothing (README row S1). */
    (void)fs; (void)ctx; (void)info; (void)mod;
    return STATUS_SUCCESS;
}

/* WinFsp's directory buffer keeps the entries sorted by name and answers every Marker
 * itself, so the core is listed once per enumeration (a Marker of NULL starts one). */
typedef struct {
    PVOID *dirbuf;
    NTSTATUS st;
} FillCtx;

static int32_t fill_entry(void *c, const uint16_t *name, uint32_t units, const sh_info *info)
{
    FillCtx *fc = c;
    UINT8 raw[sizeof(FSP_FSCTL_DIR_INFO) + 256 * sizeof(WCHAR)];
    FSP_FSCTL_DIR_INFO *d = (FSP_FSCTL_DIR_INFO *)raw;
    if (units > 255)
        return STATUS_OBJECT_NAME_INVALID;
    memset(raw, 0, sizeof raw);
    d->Size = (UINT16)(sizeof(FSP_FSCTL_DIR_INFO) + units * sizeof(WCHAR));
    fill_file_info(info, &d->FileInfo);
    memcpy(d->FileNameBuf, name, units * sizeof(WCHAR));
    if (!FspFileSystemFillDirectoryBuffer(fc->dirbuf, d, &fc->st))
        return fc->st;
    return STATUS_SUCCESS;
}

static NTSTATUS cb_ReadDirectory(FSP_FILE_SYSTEM *fs, PVOID ctx, PWSTR pattern, PWSTR marker,
                                 PVOID buf, ULONG len, PULONG pdone)
{
    T("ReadDirectory", ctx);
    File *f = ctx;
    NTSTATUS st = STATUS_SUCCESS;
    (void)pattern; /* the FSD matches patterns itself */
    if (FspFileSystemAcquireDirectoryBuffer(&f->dirbuf, marker == NULL, &st)) {
        FillCtx fc = { &f->dirbuf, STATUS_SUCCESS };
        st = rs_readdir(RS(fs), f->rs, fill_entry, &fc);
        if (NT_SUCCESS(st))
            st = fc.st;
        FspFileSystemReleaseDirectoryBuffer(&f->dirbuf);
    }
    if (!NT_SUCCESS(st))
        return st;
    FspFileSystemReadDirectoryBuffer(&f->dirbuf, marker, buf, len, pdone);
    return STATUS_SUCCESS;
}

static FSP_FILE_SYSTEM_INTERFACE g_iface = {
    cb_GetVolumeInfo,
    0, /* SetVolumeLabel */
    cb_GetSecurityByName,
    cb_Create,
    cb_Open,
    cb_Overwrite,
    cb_Cleanup,
    cb_Close,
    cb_Read,
    cb_Write,
    cb_Flush,
    cb_GetFileInfo,
    cb_SetBasicInfo,
    cb_SetFileSize,
    cb_CanDelete,
    cb_Rename,
    cb_GetSecurity,
    cb_SetSecurity,
    cb_ReadDirectory,
    /* reparse points, streams, dir-info-by-name, control, SetDelete, CreateEx, OverwriteEx,
     * EAs, dispatcher-stopped: left out on purpose (D5 G2) */
};

/* ------------------------------------------------------------------ DLL loading (D4) */

/* Reads InstallDir from HKLM `subkey` in the 64-bit registry view (the MSI is 32-bit, so its
 * key is under WOW6432Node), builds <InstallDir>bin\winfsp-x64.dll and loads exactly that file.
 * The loader is told to look in the DLL's own directory and System32 for its dependencies, never
 * in the application directory or PATH. Any missing piece is an error: no fallback to a bare name. */
uint32_t sh_load(const uint16_t *subkey, uint16_t *out, uint32_t cap)
{
    HKEY key;
    WCHAR dir[MAX_PATH], path[MAX_PATH + 32];
    DWORD type = 0, size = sizeof dir - sizeof(WCHAR);
    LONG r;
    DWORD attrs;
    HMODULE mod;

    r = RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey ? (LPCWSTR)subkey : DEFAULT_KEY, 0,
                      KEY_READ | KEY_WOW64_64KEY, &key);
    if (r != ERROR_SUCCESS)
        return (uint32_t)r;
    memset(dir, 0, sizeof dir);
    r = RegQueryValueExW(key, L"InstallDir", NULL, &type, (LPBYTE)dir, &size);
    RegCloseKey(key);
    if (r != ERROR_SUCCESS)
        return (uint32_t)r;
    if (type != REG_SZ || dir[0] == 0)
        return ERROR_INVALID_DATA;
    {
        size_t n = wcslen(dir);
        const WCHAR *sep = (dir[n - 1] == L'\\') ? L"" : L"\\";
        if (n + wcslen(sep) + wcslen(L"bin\\" DLL_NAME) + 1 > sizeof path / sizeof(WCHAR))
            return ERROR_FILENAME_EXCED_RANGE;
        swprintf(path, sizeof path / sizeof(WCHAR), L"%ls%lsbin\\%ls", dir, sep, DLL_NAME);
    }
    attrs = GetFileAttributesW(path);
    if (attrs == INVALID_FILE_ATTRIBUTES)
        return GetLastError();
    mod = LoadLibraryExW(path, NULL, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (mod == NULL)
        return GetLastError();
    if (out != NULL && cap > 0)
        GetModuleFileNameW(mod, (LPWSTR)out, cap);
    return 0;
}

uint32_t sh_module(uint16_t *out, uint32_t cap, uint32_t *count)
{
    HMODULE mod = GetModuleHandleW(DLL_NAME);
    HANDLE snap;
    MODULEENTRY32W me;
    uint32_t n = 0;
    if (mod == NULL)
        return GetLastError();
    GetModuleFileNameW(mod, (LPWSTR)out, cap);
    snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, GetCurrentProcessId());
    if (snap != INVALID_HANDLE_VALUE) {
        me.dwSize = sizeof me;
        if (Module32FirstW(snap, &me)) {
            do {
                if (_wcsicmp(me.szModule, DLL_NAME) == 0)
                    n++;
            } while (Module32NextW(snap, &me));
        }
        CloseHandle(snap);
    }
    *count = n;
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

int32_t sh_mount(void *rs_ctx, const uint16_t *mountpoint, int case_sensitive, int read_only,
                 uint32_t max_component, const uint16_t *stop_event, Shim **out)
{
    FSP_FSCTL_VOLUME_PARAMS vp;
    Shim *s;
    NTSTATUS st;

    g_trace = getenv("R5_TRACE") != NULL;
    s = calloc(1, sizeof *s);
    if (s == NULL)
        return STATUS_INSUFFICIENT_RESOURCES;
    s->rs = rs_ctx;
    if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(FIXED_SDDL, SDDL_REVISION_1, &s->sd,
                                                             &s->sd_size)) {
        st = FspNtStatusFromWin32(GetLastError());
        free(s);
        return st;
    }
    s->ctrl_evt = CreateEventW(NULL, TRUE, FALSE, NULL);
    g_ctrl_evt = s->ctrl_evt;
    if (stop_event != NULL) {
        SetLastError(0);
        s->stop_evt = CreateEventW(NULL, TRUE, FALSE, (LPCWSTR)stop_event);
        if (s->stop_evt == NULL || GetLastError() == ERROR_ALREADY_EXISTS) {
            st = FspNtStatusFromWin32(s->stop_evt == NULL ? GetLastError() : ERROR_ALREADY_EXISTS);
            goto fail;
        }
    }

    memset(&vp, 0, sizeof vp);
    vp.Version = sizeof vp;
    vp.SectorSize = ALLOCATION_UNIT;
    vp.SectorsPerAllocationUnit = 1;
    vp.MaxComponentLength = max_component; /* UTF-16 units: the driver counts units (create.c:483), not bytes */
    vp.VolumeCreationTime = 0;
    vp.VolumeSerialNumber = 0x43484f4e; /* "CHON" */
    vp.FileInfoTimeout = 1000;
    vp.CaseSensitiveSearch = case_sensitive ? 1 : 0;
    vp.CasePreservedNames = 1;
    vp.UnicodeOnDisk = 1;
    vp.PersistentAcls = 0;
    vp.ReparsePoints = 0;
    vp.ReadOnlyVolume = read_only ? 1 : 0;
    vp.PostCleanupWhenModifiedOnly = 1;
    vp.PostDispositionWhenNecessaryOnly = 1;
    vp.AllowOpenInKernelMode = 1;
    /* FileContext is one open instance (our File), not the file node: opening a name twice
     * gives two contexts (winfsp.h:164-190); the default would demand one value per file. */
    vp.UmFileContextIsUserContext2 = 1;
    vp.SupportsPosixUnlinkRename = 0;
    wcscpy_s(vp.FileSystemName, sizeof vp.FileSystemName / sizeof(WCHAR), L"chonkfs");
    /* Prefix stays empty: a disk file system, as WinFsp's own CI mounts memfs (r5 step 0). */

    st = FspFileSystemCreate(L"" FSP_FSCTL_DISK_DEVICE_NAME, &vp, &g_iface, &s->fs);
    if (!NT_SUCCESS(st))
        goto fail;
    s->fs->UserContext = s;
    st = FspFileSystemSetMountPoint(s->fs, mountpoint ? (PWSTR)mountpoint : NULL);
    if (!NT_SUCCESS(st)) {
        FspFileSystemDelete(s->fs);
        goto fail;
    }
    st = FspFileSystemStartDispatcher(s->fs, 0);
    if (!NT_SUCCESS(st)) {
        FspFileSystemDelete(s->fs);
        goto fail;
    }
    SetConsoleCtrlHandler(console_handler, TRUE);
    *out = s;
    return STATUS_SUCCESS;

fail:
    if (s->stop_evt)
        CloseHandle(s->stop_evt);
    CloseHandle(s->ctrl_evt);
    LocalFree(s->sd);
    free(s);
    return st;
}

void sh_mountpoint(Shim *s, uint16_t *out, uint32_t cap)
{
    PWSTR mp = FspFileSystemMountPoint(s->fs);
    if (mp != NULL)
        wcsncpy_s((wchar_t *)out, cap, mp, _TRUNCATE);
    else if (cap > 0)
        out[0] = 0;
}

int32_t sh_wait(Shim *s)
{
    HANDLE h[2];
    DWORD n = 0, r;
    h[n++] = s->ctrl_evt;
    if (s->stop_evt != NULL)
        h[n++] = s->stop_evt;
    r = WaitForMultipleObjects(n, h, FALSE, INFINITE);
    if (r == WAIT_OBJECT_0)
        return 2;
    if (n == 2 && r == WAIT_OBJECT_0 + 1)
        return 1;
    return -(int32_t)GetLastError();
}

void sh_stop(Shim *s)
{
    FspFileSystemStopDispatcher(s->fs);
    FspFileSystemDelete(s->fs);
    SetConsoleCtrlHandler(console_handler, FALSE);
    if (s->stop_evt)
        CloseHandle(s->stop_evt);
    CloseHandle(s->ctrl_evt);
    LocalFree(s->sd);
    free(s);
}
