/* r6 K8: a harmless stand-in for dokan2.dll, planted next to a copy of serve-dokany.exe. If the loader ever
 * picks it by bare name, DllMain writes the file named by R5_DECOY_MARK (r5's decoy.c, the same variable). */
#include <windows.h>

BOOL WINAPI DllMain(HINSTANCE h, DWORD reason, LPVOID reserved)
{
    WCHAR path[MAX_PATH];
    (void)h; (void)reserved;
    if (reason == DLL_PROCESS_ATTACH && GetEnvironmentVariableW(L"R5_DECOY_MARK", path, MAX_PATH) > 0) {
        HANDLE f = CreateFileW(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS, 0, NULL);
        if (f != INVALID_HANDLE_VALUE)
            CloseHandle(f);
    }
    return TRUE;
}
