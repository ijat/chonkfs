<#
 Run one command as its own process and wait a bounded time (D7 W3).
 Prints `EXIT <code>` when it ended, or `STUCK <pid>` when the time ran out; on
 STUCK it returns at once without waiting further and without killing: a
 process blocked in the kernel on a dead mount ignores signals, and killing a
 process that serves a mount is forbidden (W1).

   bounded.ps1 -TimeoutSec 10 -Out out.txt -Cmd <exe> [-ArgList <string>] [-WorkDir <dir>]

 stdout goes to <Out>, stderr to <Out>.err.
#>
param(
    [Parameter(Mandatory)][int]$TimeoutSec,
    [Parameter(Mandatory)][string]$Out,
    [Parameter(Mandatory)][string]$Cmd,
    [string]$ArgList = '',
    [string]$WorkDir = (Get-Location).Path
)
$ErrorActionPreference = 'Stop'
$p = @{
    FilePath               = $Cmd
    WorkingDirectory       = $WorkDir
    RedirectStandardOutput = $Out
    RedirectStandardError  = "$Out.err"
    NoNewWindow            = $true
    PassThru               = $true
}
if ($ArgList -ne '') { $p.ArgumentList = $ArgList }
$proc = Start-Process @p
$null = $proc.Handle   # keep the handle so ExitCode is readable after exit
if ($proc.WaitForExit($TimeoutSec * 1000)) {
    "EXIT $($proc.ExitCode)"
    exit 0
}
"STUCK $($proc.Id)"
exit 3
