<# Daemon-death test, reader: holds a directory handle on the mount (CreateFileW with FILE_FLAG_BACKUP_SEMANTICS) and
 every 100 ms calls GetFileInformationByHandle on it and a fresh Directory listing of the path; logs outcome and
 Win32 error with a UTC timestamp to -Log (outside the mount). After the first error it tries 5 more times and ends.
 Run only as a separate process, started by death.ps1. #>
param([Parameter(Mandatory)][string]$Dir, [Parameter(Mandatory)][string]$Log, [int]$MaxSec = 120)
$ErrorActionPreference = 'Continue'
Add-Type -TypeDefinition @'
using System; using System.Runtime.InteropServices; using Microsoft.Win32.SafeHandles;
public static class Dd {
  [StructLayout(LayoutKind.Sequential)] public struct FT { public uint lo, hi; }
  [StructLayout(LayoutKind.Sequential)] public struct BHFI { public uint attr; public FT c, a, w; public uint vol, sizeHi, sizeLo, links, idxHi, idxLo; }
  [DllImport("kernel32.dll", SetLastError=true, CharSet=CharSet.Unicode)]
  public static extern SafeFileHandle CreateFileW(string n, uint acc, uint share, IntPtr sa, uint disp, uint flags, IntPtr t);
  [DllImport("kernel32.dll", SetLastError=true)]
  public static extern bool GetFileInformationByHandle(SafeFileHandle h, out BHFI i);
  public static SafeFileHandle OpenDir(string p) { return CreateFileW(p, 0x80000000u, 7u, IntPtr.Zero, 3u, 0x02000000u, IntPtr.Zero); }
  public static int Info(SafeFileHandle h) { BHFI i; return GetFileInformationByHandle(h, out i) ? 0 : Marshal.GetLastWin32Error(); }
}
'@
$lg = New-Object System.IO.StreamWriter($Log, $false); $lg.AutoFlush = $true
function L([string]$s) { $lg.WriteLine(([DateTime]::UtcNow.ToString('HH:mm:ss.fff')) + ' ' + $s) }
$Dir = $Dir.TrimEnd('\') + '\'   # a trailing backslash cannot be passed on a command line before a quote
$h = [Dd]::OpenDir($Dir)
if ($h.IsInvalid) { L "open ERR win32=$([Runtime.InteropServices.Marshal]::GetLastWin32Error())"; exit 2 }
L "READY holding directory handle on $Dir"
$n = 0; $errs = 0; $end = (Get-Date).AddSeconds($MaxSec)
while ((Get-Date) -lt $end -and $errs -lt 6) {
    $n++
    $e = [Dd]::Info($h)
    $ls = ''
    try { $ls = [string]@([System.IO.Directory]::GetFileSystemEntries($Dir)).Count } catch { $ls = 'ERR ' + $_.Exception.GetType().Name + ' ' + $_.Exception.Message.Split("`n")[0].Trim() }
    if ($e -ne 0 -or $ls -like 'ERR*') { $errs++; L "poll $n GetFileInformationByHandle win32=$e; listing: $ls" }
    elseif ($n % 10 -eq 0) { L "poll $n ok; listing entries=$ls" }
    Start-Sleep -Milliseconds 100
}
L "END polls=$n errors=$errs"
try { $h.Dispose(); L 'handle closed' } catch { L "close ERR $($_.Exception.Message)" }
