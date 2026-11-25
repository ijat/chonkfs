/* chonkfs's Dokany shim: loads dokan2.dll (D2), mounts on a drive letter with constant options
 * (D4, D12), checks who opens files (D5), and translates Dokany's callback types into the plain
 * calls of dokany_shim.h. Every other decision lives in Rust (src/glue.rs and the mapping module).
 *
 * No Dokany function is called by name: the header's declarations are dllimport, and no import
 * library is linked, so a direct call would not link. Every call goes through `g_dk`, filled by
 * cds_load from the one module it verified. */
#include <dokan/dokan.h>
#include <sddl.h>
#include <tlhelp32.h>
#include <stdlib.h>
#include <string.h>
#include <wchar.h>
#include "dokany_shim.h"

/* One fixed descriptor for every file, as the r6 spike measured it: owner and group
 * Administrators, protected DACL granting SYSTEM, Administrators and Everyone full access. It
 * describes, it does not enforce (A5): who may open files is the requester check below. */
#define FIXED_SDDL L"O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;WD)"
#define ALLOCATION_UNIT 4096
#define VOLUME_SERIAL 0x43484f4e /* "CHON" */
#define LABEL L"chonkfs"
#define FS_NAME L"chonkfs"
/* D10: advertised as MaximumComponentLength, in UTF-16 units. */
#define MAX_COMPONENT 255
/* D12: Dokany unmounts a volume whose request outlives this; room for a slow commit. */
#define REQUEST_TIMEOUT_MS 60000
#define DLL_NAME L"dokan2.dll"
/* How long a console close waits for the image close: Windows ends the process 5 s after the
 * event. */
#define CLOSE_WAIT_MS 4500
/* CreateToolhelp32Snapshot may fail with ERROR_BAD_LENGTH while modules load; it is retried. */
#define SNAPSHOT_TRIES 5

#ifndef NT_SUCCESS
#define NT_SUCCESS(st) (((NTSTATUS)(st)) >= 0)
#endif

/* ------------------------------------------------------------------ the Dokany function table */

typedef VOID(WINAPI *fn_init)(void);
typedef int(WINAPI *fn_create_fs)(PDOKAN_OPTIONS, PDOKAN_OPERATIONS, DOKAN_HANDLE *);
typedef DWORD(WINAPI *fn_wait_closed)(DOKAN_HANDLE, DWORD);
typedef VOID(WINAPI *fn_close_handle)(DOKAN_HANDLE);
typedef BOOL(WINAPI *fn_remove_mount_point)(LPCWSTR);
typedef ULONG(WINAPI *fn_version)(void);
typedef HANDLE(WINAPI *fn_requestor_token)(PDOKAN_FILE_INFO);

static struct {
    fn_init init;
    fn_create_fs create_fs;
    fn_wait_closed wait_closed;
    fn_close_handle close_handle;
    fn_remove_mount_point remove_mount_point;
    fn_version version;
    fn_version driver_version;
    fn_requestor_token requestor_token;
} g_dk;
/* Set once every entry of g_dk is resolved; nothing calls through g_dk before. */
static volatile LONG g_loaded;
/* DokanInit ran (once per process; mounts are serialized by Rust's one-mount slot). */
static LONG g_inited;

/* ------------------------------------------------------------------ the session */

typedef union {
    SID sid;
    BYTE raw[SECURITY_MAX_SID_SIZE];
} sid_buf;

typedef union {
    TOKEN_USER user;
    BYTE raw[sizeof(TOKEN_USER) + SECURITY_MAX_SID_SIZE];
} token_user_buf;

struct cds_session {
    void *rs;
    DOKAN_HANDLE instance;
    DOKAN_OPTIONS opts;
    DOKAN_OPERATIONS ops;
    WCHAR mountpoint[4];
    PSECURITY_DESCRIPTOR sd;
    ULONG sd_size;
    sid_buf owner; /* the serving process's user, read once at mount (D5) */
    int case_sensitive;
    int read_only;
};

#define SESSION(fi) ((cds_session *)(uintptr_t)(fi)->DokanOptions->GlobalContext)
#define RS(fi) (SESSION(fi)->rs)
/* Every callback after ZwCreateFile works on an open context; 0 is "none". */
#define NEED_FILE(fi)                                                                              \
    do {                                                                                           \
        if ((fi)->Context == 0)                                                                    \
            return STATUS_INVALID_HANDLE;                                                          \
    } while (0)

static void split_filetime(uint64_t t, FILETIME *out)
{
    out->dwLowDateTime = (DWORD)(t & 0xFFFFFFFFu);
    out->dwHighDateTime = (DWORD)(t >> 32);
}

static uint64_t join_filetime(const FILETIME *t)
{
    return t == NULL ? 0 : ((uint64_t)t->dwHighDateTime << 32) | t->dwLowDateTime;
}

static void copy_name(LPWSTR dst, DWORD cap, LPCWSTR src)
{
    if (dst != NULL && cap > 0)
        wcsncpy_s(dst, cap, src, _TRUNCATE);
}

/* ------------------------------------------------------------------ the requester check (D5) */

/* The one decision: the mounting user and LocalSystem may open files, nobody else. Anything that
 * is not a valid SID is denied. */
static int requester_allowed(PSID requester, PSID owner)
{
    if (requester == NULL || owner == NULL || !IsValidSid(requester) || !IsValidSid(owner))
        return 0;
    if (EqualSid(requester, owner))
        return 1;
    return IsWellKnownSid(requester, WinLocalSystemSid) ? 1 : 0;
}

/* The user SID of `token` into `out`; 0 on any failure. */
static int token_user(HANDLE token, token_user_buf *out)
{
    DWORD len = 0;
    return GetTokenInformation(token, TokenUser, out, (DWORD)sizeof *out, &len) ? 1 : 0;
}

/* Whether `token` is one whose user alone may decide (1), or a confined one (0). Dokany makes
 * no access check of its own (security review S1), so the confinements Windows applies through a
 * file system's access check are applied here: a token that only identifies (impersonation below
 * SecurityImpersonation), an AppContainer, a restricted or write-restricted token, and an
 * integrity level below medium are refused whatever their user. Any query that fails is 0. */
static int token_unconfined(HANDLE token)
{
    TOKEN_TYPE type;
    SECURITY_IMPERSONATION_LEVEL level;
    DWORD app = 1;
    DWORD len = 0;
    /* Room for an empty list only: a token with any restricting SID doesn't fit and is refused. */
    TOKEN_GROUPS restricting;
    union {
        TOKEN_MANDATORY_LABEL label;
        BYTE raw[sizeof(TOKEN_MANDATORY_LABEL) + SECURITY_MAX_SID_SIZE];
    } il;
    PSID sid;
    PUCHAR count;

    if (!GetTokenInformation(token, TokenType, &type, (DWORD)sizeof type, &len))
        return 0;
    if (type == TokenImpersonation) {
        if (!GetTokenInformation(token, TokenImpersonationLevel, &level, (DWORD)sizeof level, &len)
            || level < SecurityImpersonation)
            return 0;
    } else if (type != TokenPrimary) {
        return 0;
    }
    if (!GetTokenInformation(token, TokenIsAppContainer, &app, (DWORD)sizeof app, &len) || app != 0)
        return 0;
    if (!GetTokenInformation(token, TokenRestrictedSids, &restricting, (DWORD)sizeof restricting,
                             &len)
        || restricting.GroupCount != 0)
        return 0;
    if (!GetTokenInformation(token, TokenIntegrityLevel, &il, (DWORD)sizeof il, &len))
        return 0;
    sid = il.label.Label.Sid;
    if (sid == NULL || !IsValidSid(sid))
        return 0;
    count = GetSidSubAuthorityCount(sid);
    if (count == NULL || *count == 0)
        return 0;
    return *GetSidSubAuthority(sid, (DWORD)*count - 1) >= SECURITY_MANDATORY_MEDIUM_RID ? 1 : 0;
}

/* The whole decision on a requester's token: unconfined, and its user allowed. */
static int token_allowed(HANDLE token, PSID owner)
{
    token_user_buf buf;
    if (!token_unconfined(token) || !token_user(token, &buf))
        return 0;
    return requester_allowed(buf.user.User.Sid, owner);
}

/* Fails closed: a token that can't be opened or read is a denial. The token is always closed. */
static NTSTATUS check_requester(cds_session *s, PDOKAN_FILE_INFO fi)
{
    int ok;
    HANDLE token = g_dk.requestor_token(fi);
    if (token == NULL || token == INVALID_HANDLE_VALUE)
        return STATUS_ACCESS_DENIED;
    ok = token_allowed(token, &s->owner.sid);
    CloseHandle(token);
    return ok ? STATUS_SUCCESS : STATUS_ACCESS_DENIED;
}

int32_t cds_requester_decision_for_test(const uint16_t *requester, const uint16_t *owner)
{
    PSID r = NULL, o = NULL;
    int32_t decision = -1;
    if (ConvertStringSidToSidW((LPCWSTR)requester, &r) && ConvertStringSidToSidW((LPCWSTR)owner, &o))
        decision = requester_allowed(r, o);
    if (r != NULL)
        LocalFree(r);
    if (o != NULL)
        LocalFree(o);
    return decision;
}

/* Sets `token`'s integrity level to the label SID `label` ("S-1-16-4096"); 1 on success. */
static int set_integrity(HANDLE token, LPCWSTR label)
{
    TOKEN_MANDATORY_LABEL tml;
    PSID sid = NULL;
    BOOL ok;
    if (!ConvertStringSidToSidW(label, &sid))
        return 0;
    tml.Label.Sid = sid;
    tml.Label.Attributes = SE_GROUP_INTEGRITY;
    ok = SetTokenInformation(token, TokenIntegrityLevel, &tml,
                             (DWORD)(sizeof tml + GetLengthSid(sid)));
    LocalFree(sid);
    return ok ? 1 : 0;
}

int32_t cds_token_decision_for_test(int32_t kind)
{
    HANDLE own = NULL, made = NULL;
    token_user_buf me;
    SID_AND_ATTRIBUTES restrict_to;
    int32_t decision = -1;
    int built = 0;

    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &own))
        return -1;
    if (!token_user(own, &me)) {
        CloseHandle(own);
        return -1;
    }
    restrict_to.Sid = me.user.User.Sid;
    restrict_to.Attributes = 0;
    switch (kind) {
    case CDS_TOKEN_PRIMARY:
        built = DuplicateTokenEx(own, MAXIMUM_ALLOWED, NULL, SecurityImpersonation, TokenPrimary,
                                 &made);
        break;
    case CDS_TOKEN_IMPERSONATION:
    case CDS_TOKEN_IMPERSONATION_DELEGATION:
    case CDS_TOKEN_IDENTIFICATION:
    case CDS_TOKEN_ANONYMOUS:
        built = DuplicateTokenEx(own, MAXIMUM_ALLOWED, NULL,
                                 kind == CDS_TOKEN_IMPERSONATION      ? SecurityImpersonation
                                 : kind == CDS_TOKEN_IMPERSONATION_DELEGATION ? SecurityDelegation
                                 : kind == CDS_TOKEN_IDENTIFICATION   ? SecurityIdentification
                                                                      : SecurityAnonymous,
                                 TokenImpersonation, &made);
        break;
    case CDS_TOKEN_RESTRICTED:
        built = CreateRestrictedToken(own, 0, 0, NULL, 0, NULL, 1, &restrict_to, &made);
        break;
    case CDS_TOKEN_WRITE_RESTRICTED:
        built = CreateRestrictedToken(own, WRITE_RESTRICTED, 0, NULL, 0, NULL, 1, &restrict_to,
                                      &made);
        break;
    case CDS_TOKEN_MEDIUM:
    case CDS_TOKEN_LOW:
    case CDS_TOKEN_UNTRUSTED:
        built = DuplicateTokenEx(own, MAXIMUM_ALLOWED, NULL, SecurityImpersonation, TokenPrimary,
                                 &made)
                && set_integrity(made, kind == CDS_TOKEN_MEDIUM ? L"S-1-16-8192"
                                       : kind == CDS_TOKEN_LOW  ? L"S-1-16-4096"
                                                                : L"S-1-16-0");
        break;
    default:
        break;
    }
    if (built)
        decision = token_allowed(made, me.user.User.Sid);
    if (made != NULL)
        CloseHandle(made);
    CloseHandle(own);
    return decision;
}

/* ------------------------------------------------------------------ callbacks */

static NTSTATUS DOKAN_CALLBACK cb_ZwCreateFile(LPCWSTR name, PDOKAN_IO_SECURITY_CONTEXT sc,
                                               ACCESS_MASK access, ULONG attrs, ULONG share,
                                               ULONG disposition, ULONG options,
                                               PDOKAN_FILE_INFO fi)
{
    cds_session *s = SESSION(fi);
    uint64_t handle = 0;
    int32_t is_dir = 0;
    NTSTATUS st;
    (void)sc;    /* the descriptor is fixed; access is decided by the requester check */
    (void)share; /* sharing is the driver's */
    st = check_requester(s, fi);
    if (!NT_SUCCESS(st))
        return st;
    st = cd_create(s->rs, (const uint16_t *)name, access, attrs, disposition, options,
                   fi->ProcessId, &handle, &is_dir);
    if (handle != 0) {
        fi->Context = handle;
        fi->IsDirectory = is_dir ? TRUE : FALSE;
    }
    return st;
}

static void DOKAN_CALLBACK cb_Cleanup(LPCWSTR name, PDOKAN_FILE_INFO fi)
{
    /* Only a delete needs work here. The context stays: a cached or mapped write may still
     * arrive after Cleanup, so the core's release happens in CloseFile. */
    if (fi->DeletePending && fi->Context != 0)
        cd_cleanup_delete(RS(fi), fi->Context, (const uint16_t *)name, fi->ProcessId);
}

static void DOKAN_CALLBACK cb_CloseFile(LPCWSTR name, PDOKAN_FILE_INFO fi)
{
    (void)name;
    if (fi->Context != 0) {
        cd_close(RS(fi), fi->Context);
        fi->Context = 0;
    }
}

static NTSTATUS DOKAN_CALLBACK cb_ReadFile(LPCWSTR name, LPVOID buf, DWORD len, LPDWORD done,
                                           LONGLONG off, PDOKAN_FILE_INFO fi)
{
    (void)name;
    *done = 0;
    NEED_FILE(fi);
    return cd_read(RS(fi), fi->Context, buf, (uint64_t)off, len, (uint32_t *)done);
}

static NTSTATUS DOKAN_CALLBACK cb_WriteFile(LPCWSTR name, LPCVOID buf, DWORD len, LPDWORD done,
                                            LONGLONG off, PDOKAN_FILE_INFO fi)
{
    (void)name;
    *done = 0;
    NEED_FILE(fi);
    return cd_write(RS(fi), fi->Context, buf, (uint64_t)off, len, fi->WriteToEndOfFile,
                    fi->PagingIo, (uint32_t *)done);
}

static NTSTATUS DOKAN_CALLBACK cb_FlushFileBuffers(LPCWSTR name, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    return cd_flush(RS(fi), fi->Context);
}

static NTSTATUS DOKAN_CALLBACK cb_GetFileInformation(LPCWSTR name,
                                                     LPBY_HANDLE_FILE_INFORMATION out,
                                                     PDOKAN_FILE_INFO fi)
{
    cds_info in;
    NTSTATUS st;
    (void)name;
    NEED_FILE(fi);
    memset(&in, 0, sizeof in);
    st = cd_getinfo(RS(fi), fi->Context, &in);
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
    /* NTFS reports 1 for a directory; a file reports the core's link count. */
    out->nNumberOfLinks = (in.attrs & FILE_ATTRIBUTE_DIRECTORY) || in.nlink == 0 ? 1 : in.nlink;
    out->nFileIndexHigh = (DWORD)(in.ino >> 32);
    out->nFileIndexLow = (DWORD)(in.ino & 0xFFFFFFFFu);
    return STATUS_SUCCESS;
}

/* The listing is read once per FindFiles call; Dokany filters by pattern itself (no
 * FindFilesWithPattern). */
typedef struct {
    PFillFindData fill;
    PDOKAN_FILE_INFO fi;
} fill_ctx;

static int32_t fill_entry(void *c, const uint16_t *name, uint32_t units, const cds_info *info)
{
    fill_ctx *fc = c;
    WIN32_FIND_DATAW fd;
    /* cFileName holds MAX_PATH units with its NUL; a stored name is at most 255 bytes, so
     * nothing is left out in practice. */
    if (units >= MAX_PATH)
        return STATUS_SUCCESS;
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
    fill_ctx fc;
    (void)name;
    NEED_FILE(fi);
    fc.fill = fill;
    fc.fi = fi;
    return cd_readdir(RS(fi), fi->Context, fill_entry, &fc);
}

static NTSTATUS DOKAN_CALLBACK cb_SetFileAttributes(LPCWSTR name, DWORD attrs, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    return cd_setattrs(RS(fi), fi->Context, attrs, fi->ProcessId);
}

static NTSTATUS DOKAN_CALLBACK cb_SetFileTime(LPCWSTR name, CONST FILETIME *ct, CONST FILETIME *at,
                                              CONST FILETIME *wt, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    /* Dokany passes no change time; a NULL time is "leave it". */
    return cd_settimes(RS(fi), fi->Context, join_filetime(ct), join_filetime(at),
                       join_filetime(wt), fi->ProcessId);
}

static NTSTATUS DOKAN_CALLBACK cb_DeleteFile(LPCWSTR name, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    return cd_delete(RS(fi), fi->Context, fi->DeletePending);
}

static NTSTATUS DOKAN_CALLBACK cb_DeleteDirectory(LPCWSTR name, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    return cd_delete(RS(fi), fi->Context, fi->DeletePending);
}

static NTSTATUS DOKAN_CALLBACK cb_MoveFile(LPCWSTR name, LPCWSTR newname, BOOL replace,
                                           PDOKAN_FILE_INFO fi)
{
    return cd_rename(RS(fi), (const uint16_t *)name, (const uint16_t *)newname, replace ? 1 : 0,
                     fi->ProcessId);
}

static NTSTATUS DOKAN_CALLBACK cb_SetEndOfFile(LPCWSTR name, LONGLONG size, PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    return cd_setsize(RS(fi), fi->Context, (uint64_t)size, 0, fi->ProcessId);
}

static NTSTATUS DOKAN_CALLBACK cb_SetAllocationSize(LPCWSTR name, LONGLONG size,
                                                    PDOKAN_FILE_INFO fi)
{
    (void)name;
    NEED_FILE(fi);
    return cd_setsize(RS(fi), fi->Context, (uint64_t)size, 1, fi->ProcessId);
}

static NTSTATUS DOKAN_CALLBACK cb_GetDiskFreeSpace(PULONGLONG avail, PULONGLONG total,
                                                   PULONGLONG free_bytes, PDOKAN_FILE_INFO fi)
{
    uint64_t t = 0, f = 0;
    NTSTATUS st = cd_volinfo(RS(fi), &t, &f);
    if (!NT_SUCCESS(st))
        return st;
    *total = t;
    *free_bytes = f;
    *avail = f;
    return STATUS_SUCCESS;
}

static NTSTATUS DOKAN_CALLBACK cb_GetVolumeInformation(LPWSTR label, DWORD label_len,
                                                       LPDWORD serial, LPDWORD max_component,
                                                       LPDWORD flags, LPWSTR fs_name,
                                                       DWORD fs_name_len, PDOKAN_FILE_INFO fi)
{
    cds_session *s = SESSION(fi);
    copy_name(label, label_len, LABEL);
    *serial = VOLUME_SERIAL;
    *max_component = MAX_COMPONENT;
    *flags = FILE_CASE_PRESERVED_NAMES | FILE_UNICODE_ON_DISK |
             (s->case_sensitive ? FILE_CASE_SENSITIVE_SEARCH : 0) |
             (s->read_only ? FILE_READ_ONLY_VOLUME : 0);
    copy_name(fs_name, fs_name_len, FS_NAME);
    return STATUS_SUCCESS;
}

/* The fixed descriptor, cut to the parts asked for. A buffer that is too short gets
 * STATUS_BUFFER_OVERFLOW with the length needed, and the caller asks again. */
static NTSTATUS DOKAN_CALLBACK cb_GetFileSecurity(LPCWSTR name, PSECURITY_INFORMATION info,
                                                  PSECURITY_DESCRIPTOR sd, ULONG len,
                                                  PULONG needed, PDOKAN_FILE_INFO fi)
{
    cds_session *s = SESSION(fi);
    DWORD need = 0;
    (void)name;
    if (GetPrivateObjectSecurity(s->sd, *info, sd, len, &need)) {
        *needed = need;
        return STATUS_SUCCESS;
    }
    if (GetLastError() == ERROR_INSUFFICIENT_BUFFER) {
        *needed = need;
        return STATUS_BUFFER_OVERFLOW;
    }
    return STATUS_INVALID_PARAMETER;
}

static NTSTATUS DOKAN_CALLBACK cb_SetFileSecurity(LPCWSTR name, PSECURITY_INFORMATION info,
                                                  PSECURITY_DESCRIPTOR sd, ULONG len,
                                                  PDOKAN_FILE_INFO fi)
{
    /* Succeeds and changes nothing: the descriptor is fixed. */
    (void)name;
    (void)info;
    (void)sd;
    (void)len;
    (void)fi;
    return STATUS_SUCCESS;
}

/* ------------------------------------------------------------------ DLL loading (D2) */

static uint32_t load_failed(cds_load_result *out, uint32_t stage, DWORD error)
{
    out->stage = stage;
    out->error = error;
    return stage;
}

/* Counts the modules of this process named dokan2.dll. Returns 0, else a Win32 error. */
static DWORD count_modules(uint32_t *count)
{
    HANDLE snap = INVALID_HANDLE_VALUE;
    MODULEENTRY32W me;
    uint32_t n = 0;
    int tries;
    for (tries = 0; tries < SNAPSHOT_TRIES; tries++) {
        DWORD e;
        snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32,
                                        GetCurrentProcessId());
        if (snap != INVALID_HANDLE_VALUE)
            break;
        e = GetLastError();
        if (e != ERROR_BAD_LENGTH)
            return e != 0 ? e : ERROR_GEN_FAILURE;
    }
    if (snap == INVALID_HANDLE_VALUE)
        return ERROR_BAD_LENGTH;
    me.dwSize = sizeof me;
    if (Module32FirstW(snap, &me)) {
        do {
            if (_wcsicmp(me.szModule, DLL_NAME) == 0)
                n++;
        } while (Module32NextW(snap, &me));
    }
    CloseHandle(snap);
    *count = n;
    return 0;
}

static FARPROC resolve(HMODULE mod, const char *name, cds_load_result *out)
{
    FARPROC p = GetProcAddress(mod, name);
    if (p == NULL && out->symbol[0] == '\0') {
        out->error = GetLastError();
        strncpy_s(out->symbol, sizeof out->symbol, name, _TRUNCATE);
    }
    return p;
}

uint32_t cds_load(cds_load_result *out)
{
    WCHAR sys[MAX_PATH], want[MAX_PATH + 16], got[MAX_PATH + 1];
    HMODULE mod;
    DWORD n, e;
    UINT len;

    memset(out, 0, sizeof *out);
    len = GetSystemDirectoryW(sys, MAX_PATH);
    if (len == 0 || len >= MAX_PATH)
        return load_failed(out, CDS_LOAD_SYSTEM_DIR, len == 0 ? GetLastError() : ERROR_BUFFER_OVERFLOW);
    if (swprintf(want, sizeof want / sizeof want[0], L"%ls\\%ls", sys, DLL_NAME) < 0)
        return load_failed(out, CDS_LOAD_SYSTEM_DIR, ERROR_BUFFER_OVERFLOW);

    /* System32 only: neither the application's directory, the current directory nor PATH. */
    mod = LoadLibraryExW(DLL_NAME, NULL, LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (mod == NULL)
        return load_failed(out, CDS_LOAD_LIBRARY, GetLastError());

    /* A module of that base name loaded earlier from elsewhere would be returned instead. */
    n = GetModuleFileNameW(mod, got, sizeof got / sizeof got[0]);
    if (n == 0 || n >= sizeof got / sizeof got[0]) {
        e = n == 0 ? GetLastError() : ERROR_BUFFER_OVERFLOW;
        FreeLibrary(mod);
        return load_failed(out, CDS_LOAD_MODULE_PATH, e);
    }
    wcsncpy_s((wchar_t *)out->path, sizeof out->path / sizeof out->path[0], got, _TRUNCATE);
    if (_wcsicmp(got, want) != 0) {
        FreeLibrary(mod);
        return load_failed(out, CDS_LOAD_WRONG_PATH, 0);
    }
    e = count_modules(&out->modules);
    if (e != 0) {
        FreeLibrary(mod);
        return load_failed(out, CDS_LOAD_SNAPSHOT, e);
    }
    if (out->modules != 1) {
        FreeLibrary(mod);
        return load_failed(out, CDS_LOAD_MODULE_COUNT, 0);
    }

    g_dk.init = (fn_init)resolve(mod, "DokanInit", out);
    g_dk.create_fs = (fn_create_fs)resolve(mod, "DokanCreateFileSystem", out);
    g_dk.wait_closed = (fn_wait_closed)resolve(mod, "DokanWaitForFileSystemClosed", out);
    g_dk.close_handle = (fn_close_handle)resolve(mod, "DokanCloseHandle", out);
    g_dk.remove_mount_point = (fn_remove_mount_point)resolve(mod, "DokanRemoveMountPoint", out);
    g_dk.version = (fn_version)resolve(mod, "DokanVersion", out);
    g_dk.driver_version = (fn_version)resolve(mod, "DokanDriverVersion", out);
    g_dk.requestor_token = (fn_requestor_token)resolve(mod, "DokanOpenRequestorToken", out);
    if (out->symbol[0] != '\0') {
        memset(&g_dk, 0, sizeof g_dk);
        FreeLibrary(mod);
        return load_failed(out, CDS_LOAD_SYMBOL, out->error);
    }
    out->version = g_dk.version();
    out->driver_version = g_dk.driver_version();
    /* The module stays loaded for the life of the process. */
    InterlockedExchange(&g_loaded, 1);
    return CDS_LOAD_OK;
}

/* ------------------------------------------------------------------ console (foreground mounts) */

static volatile LONG g_console_requested;
/* 1 while console_handler is registered. */
static volatile LONG g_console_registered;
/* Set once the process finished with the image (cds_console_release); created once, never
 * closed (a waiting handler may hold it). */
static HANDLE g_console_done;

/* A background daemon is started without a console (DETACHED_PROCESS), so only a foreground
 * mount gets these events. The handler stays registered from the mount until the process has
 * closed the image (cds_console_release), so a close during the stop and the image close still
 * waits instead of ending the process at once. */
static BOOL WINAPI console_handler(DWORD type)
{
    switch (type) {
    case CTRL_C_EVENT:
    case CTRL_BREAK_EVENT:
        InterlockedExchange(&g_console_requested, 1);
        return TRUE;
    case CTRL_CLOSE_EVENT:
        InterlockedExchange(&g_console_requested, 1);
        /* The process ends when this returns: wait for the image to be closed, up to the time
         * Windows allows. A process that exits first ends this wait with it. */
        if (g_console_done != NULL)
            WaitForSingleObject(g_console_done, CLOSE_WAIT_MS);
        return TRUE;
    default:
        return FALSE;
    }
}

void cds_console_attach(void)
{
    if (g_console_done == NULL)
        g_console_done = CreateEventW(NULL, TRUE, FALSE, NULL);
    else
        ResetEvent(g_console_done);
    InterlockedExchange(&g_console_requested, 0);
    if (InterlockedExchange(&g_console_registered, 1) == 0)
        SetConsoleCtrlHandler(console_handler, TRUE);
}

void cds_console_release(void)
{
    if (InterlockedExchange(&g_console_registered, 0) != 0)
        SetConsoleCtrlHandler(console_handler, FALSE);
    if (g_console_done != NULL)
        SetEvent(g_console_done);
}

int32_t cds_console_requested(void)
{
    return InterlockedCompareExchange(&g_console_requested, 0, 0) != 0 ? 1 : 0;
}

/* ------------------------------------------------------------------ mount lifecycle */

const char *cds_mount_code_name(int32_t code)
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

static int is_letter(uint16_t letter)
{
    return letter >= 'A' && letter <= 'Z';
}

static void free_session(cds_session *s)
{
    if (s->sd != NULL)
        LocalFree(s->sd);
    free(s);
}

/* This process's user SID into `out`. Returns 0, else a Win32 error. */
static DWORD own_user(sid_buf *out)
{
    HANDLE token;
    token_user_buf buf;
    DWORD e = 0;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token))
        return GetLastError();
    if (!token_user(token, &buf))
        e = GetLastError();
    else if (!CopySid((DWORD)sizeof out->raw, &out->sid, buf.user.User.Sid))
        e = GetLastError();
    CloseHandle(token);
    return e;
}

int32_t cds_mount(void *ctx, uint16_t letter, int32_t case_sensitive, int32_t read_only,
                  cds_session **out)
{
    cds_session *s;
    DWORD e;
    int rc;

    *out = NULL;
    if (InterlockedCompareExchange(&g_loaded, 0, 0) == 0)
        return ERROR_DLL_NOT_FOUND;
    if (!is_letter(letter))
        return ERROR_INVALID_DRIVE;
    s = calloc(1, sizeof *s);
    if (s == NULL)
        return ERROR_NOT_ENOUGH_MEMORY;
    s->rs = ctx;
    s->case_sensitive = case_sensitive != 0;
    s->read_only = read_only != 0;
    if (!ConvertStringSecurityDescriptorToSecurityDescriptorW(FIXED_SDDL, SDDL_REVISION_1, &s->sd,
                                                              &s->sd_size)) {
        e = GetLastError();
        free_session(s);
        return (int32_t)e;
    }
    e = own_user(&s->owner);
    if (e != 0) {
        free_session(s);
        return (int32_t)e;
    }

    /* D4: the letter is the only thing from the caller in DOKAN_OPTIONS. */
    s->mountpoint[0] = (WCHAR)letter;
    s->mountpoint[1] = L':';
    s->mountpoint[2] = L'\\';
    s->mountpoint[3] = L'\0';

    /* D12: constant options. No MOUNT_MANAGER (it silently picks another letter), no
     * CURRENT_SESSION, no debug output. */
    s->opts.Version = DOKAN_VERSION;
    s->opts.SingleThread = FALSE;
    s->opts.Options = (s->case_sensitive ? DOKAN_OPTION_CASE_SENSITIVE : 0) |
                      (s->read_only ? DOKAN_OPTION_WRITE_PROTECT : 0);
    s->opts.GlobalContext = (ULONG64)(uintptr_t)s;
    s->opts.MountPoint = s->mountpoint;
    s->opts.UNCName = NULL;
    s->opts.Timeout = REQUEST_TIMEOUT_MS;
    s->opts.AllocationUnitSize = ALLOCATION_UNIT;
    s->opts.SectorSize = ALLOCATION_UNIT;
    s->opts.VolumeSecurityDescriptorLength = 0;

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
    /* Left unset on purpose, as the r6 spike measured: LockFile/UnlockFile (no
     * FILELOCK_USER_MODE), FindStreams (no ALT_STREAM), FindFilesWithPattern, Mounted,
     * Unmounted. */

    if (InterlockedCompareExchange(&g_inited, 1, 0) == 0)
        g_dk.init();
    rc = g_dk.create_fs(&s->opts, &s->ops, &s->instance);
    if (rc != DOKAN_SUCCESS) {
        free_session(s);
        return rc;
    }
    *out = s;
    return 0;
}

int32_t cds_closed(cds_session *s)
{
    return g_dk.wait_closed(s->instance, 0) == WAIT_OBJECT_0 ? 1 : 0;
}

void cds_unmount(cds_session *s)
{
    g_dk.close_handle(s->instance);
    free_session(s);
}

int32_t cds_remove_mount_point(uint16_t letter)
{
    WCHAR mp[4];
    if (InterlockedCompareExchange(&g_loaded, 0, 0) == 0 || !is_letter(letter))
        return -1;
    mp[0] = (WCHAR)letter;
    mp[1] = L':';
    mp[2] = L'\\';
    mp[3] = L'\0';
    return g_dk.remove_mount_point(mp) ? 1 : 0;
}
