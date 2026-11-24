/* r5 E1: starts a command in its own process group on this console, waits for "READY" in its
 * stdout file, sends CTRL_BREAK to the group (what `GenerateConsoleCtrlEvent` can aim at: a real
 * Ctrl+C keypress cannot be sent to one process group) and reports how the child ended.
 *   ctrlsend <stdout-file> <stderr-file> "<command line>" */
#include <windows.h>
#include <stdio.h>
#include <string.h>

static int has_ready(const wchar_t *path)
{
    char buf[4096];
    DWORD n = 0;
    HANDLE h = CreateFileW(path, GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, NULL, OPEN_EXISTING, 0, NULL);
    if (h == INVALID_HANDLE_VALUE)
        return 0;
    ReadFile(h, buf, sizeof buf - 1, &n, NULL);
    CloseHandle(h);
    buf[n] = 0;
    return strstr(buf, "READY") != NULL;
}

int wmain(int argc, wchar_t **argv)
{
    SECURITY_ATTRIBUTES sa = { sizeof sa, NULL, TRUE };
    STARTUPINFOW si;
    PROCESS_INFORMATION pi;
    HANDLE out, err;
    wchar_t cmd[4096];
    DWORD code = 0, t0, tsend;
    int i;
    if (argc != 4) {
        fwprintf(stderr, L"usage: ctrlsend <out> <err> \"<command line>\"\n");
        return 2;
    }
    out = CreateFileW(argv[1], GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, &sa, CREATE_ALWAYS, 0, NULL);
    err = CreateFileW(argv[2], GENERIC_WRITE, FILE_SHARE_READ | FILE_SHARE_WRITE, &sa, CREATE_ALWAYS, 0, NULL);
    memset(&si, 0, sizeof si);
    si.cb = sizeof si;
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdOutput = out;
    si.hStdError = err;
    si.hStdInput = GetStdHandle(STD_INPUT_HANDLE);
    wcscpy_s(cmd, 4096, argv[3]);
    if (!CreateProcessW(NULL, cmd, NULL, NULL, TRUE, CREATE_NEW_PROCESS_GROUP, NULL, NULL, &si, &pi)) {
        wprintf(L"CreateProcess failed: %lu\n", GetLastError());
        return 3;
    }
    for (i = 0; i < 300 && !has_ready(argv[1]); i++) {
        if (WaitForSingleObject(pi.hProcess, 100) == WAIT_OBJECT_0)
            break;
    }
    if (!has_ready(argv[1])) {
        wprintf(L"child never printed READY\n");
        return 4;
    }
    Sleep(1000);
    tsend = GetTickCount();
    wprintf(L"GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid %lu) = %d\n", pi.dwProcessId,
            GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pi.dwProcessId));
    t0 = WaitForSingleObject(pi.hProcess, 15000);
    if (t0 == WAIT_OBJECT_0) {
        GetExitCodeProcess(pi.hProcess, &code);
        wprintf(L"child exited with code %lu after %lu ms\n", code, GetTickCount() - tsend);
    } else {
        wprintf(L"STUCK %lu: child still running after 15 s (not killed)\n", pi.dwProcessId);
    }
    return 0;
}
