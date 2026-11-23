<# Daemon-death test, writer: appends 4 KiB blocks to a file on the mount in a loop, FlushFileBuffers every 20th
 block, logs every outcome with a UTC timestamp to -Log (a file outside the mount). After the first error it tries
 5 more times and ends. Run only as a separate process, started by death.ps1. #>
param([Parameter(Mandatory)][string]$Path, [Parameter(Mandatory)][string]$Log, [int]$MaxSec = 120)
$ErrorActionPreference = 'Continue'
$lg = New-Object System.IO.StreamWriter($Log, $false); $lg.AutoFlush = $true
function L([string]$s) { $lg.WriteLine(([DateTime]::UtcNow.ToString('HH:mm:ss.fff')) + ' ' + $s) }
$buf = New-Object byte[] 4096
(New-Object System.Random 5).NextBytes($buf)
$fs = $null
try { $fs = New-Object System.IO.FileStream($Path, [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::Write, [IO.FileShare]::ReadWrite, 4096) }
catch { L "open ERR $($_.Exception.Message)"; exit 2 }
L "READY $Path"
$n = 0; $errs = 0; $end = (Get-Date).AddSeconds($MaxSec)
while ((Get-Date) -lt $end -and $errs -lt 6) {
    $n++
    try {
        $fs.Write($buf, 0, $buf.Length)
        if ($n % 20 -eq 0) { $fs.Flush($true); L "block $n written, FlushFileBuffers ok" }
        elseif ($n % 5 -eq 0) { $fs.Flush(); L "block $n written" }
    } catch {
        $errs++
        L ("block $n ERR {0} hresult=0x{1:X8} {2}" -f $_.Exception.GetType().Name, $_.Exception.HResult, $_.Exception.Message.Split("`n")[0].Trim())
    }
    Start-Sleep -Milliseconds 10
}
L "END blocks-attempted=$n errors=$errs"
try { $fs.Dispose(); L 'dispose ok' } catch { L "dispose ERR $($_.Exception.Message.Split("`n")[0].Trim())" }
