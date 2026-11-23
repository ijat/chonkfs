<#
 Shared helpers for probes.ps1 (r5 step 2). Dot-sourced. Everything that touches a mount runs
 through bounded.ps1 (D7 W3); `serve` is only ever stopped through its stop event (W1), and a
 probe never ends its SSH session with a serve still running (the session's end would kill it).
#>
$ErrorActionPreference = 'Continue'
$R5      = Join-Path $env:USERPROFILE 'r5'
$IMG     = Join-Path $R5 'img-master'     # masters, copied from the Mac (make-images.sh)
$RUN     = Join-Path $R5 'run'            # per-probe image copies and raw outputs
$SERVE   = if ($env:R5_SERVE) { $env:R5_SERVE } else { Join-Path $R5 'src\spikes\r5-winfsp\target\debug\serve.exe' }
$BOUNDED = Join-Path $PSScriptRoot 'bounded.ps1'
$env:RUST_BACKTRACE = '1'
if ($env:R5_TRACE_ON) { $env:R5_TRACE = '1' }
$PSF     = 'powershell.exe'
$PSARGS  = '-NoProfile -ExecutionPolicy Bypass -File'
New-Item -ItemType Directory -Force $RUN | Out-Null
$script:live = @{}                        # name -> @{Proc; Event}

function Say([string]$s) { Write-Host $s }

# Runs a command bounded; prints the command line, the verdict and the captured output.
function Bnd([string]$Tag, [int]$Sec, [string]$Exe, [string]$ArgStr = '', [string]$Cwd = $R5) {
    $out = Join-Path $RUN "$Tag.txt"
    Remove-Item $out, "$out.err" -ErrorAction SilentlyContinue
    $v = & $BOUNDED -TimeoutSec $Sec -Out $out -Cmd $Exe -ArgList $ArgStr -WorkDir $Cwd
    Say "`$ $Exe $ArgStr"
    Say "  -> $v"
    if (Test-Path $out) { Get-Content $out | ForEach-Object { Say "  | $_" } }
    if ((Test-Path "$out.err") -and (Get-Item "$out.err").Length -gt 0) {
        Get-Content "$out.err" | ForEach-Object { Say "  ! $_" }
    }
    return $v
}

# Runs one of the helper .ps1 files next to this one, bounded.
function BndPs([string]$Tag, [int]$Sec, [string]$Script, [string]$ArgStr = '') {
    return Bnd $Tag $Sec $PSF "$PSARGS `"$(Join-Path $PSScriptRoot $Script)`" $ArgStr"
}

# True when the mount root is gone (a bounded Test-Path says False), polled up to $Sec seconds.
function Wait-Gone([string]$Mount, [int]$Sec = 10) {
    $t = Get-Date
    do {
        $v = & $BOUNDED -TimeoutSec 5 -Out (Join-Path $RUN 'gone.txt') -Cmd $PSF `
            -ArgList "$PSARGS `"$(Join-Path $PSScriptRoot 'testpath.ps1')`" -Drive $Mount" -WorkDir $R5
        if ($v -like 'STUCK*') { Say "STUCK checking $Mount ($v): stop and report (D7)"; return $false }
        $gone = (Get-Content (Join-Path $RUN 'gone.txt') -ErrorAction SilentlyContinue) -match 'False'
        if (-not $gone) { Start-Sleep -Milliseconds 100 }
    } until ($gone -or ((Get-Date) - $t).TotalSeconds -gt $Sec)
    Say ("Test-Path $Mount\ is False: {0} after {1:N2} s" -f [bool]$gone, ((Get-Date) - $t).TotalSeconds)
    return [bool]$gone
}

# Copies a master image to run\<name>.chonk, starts serve on it, waits for READY (<= 30 s).
function Start-Serve([string]$Name, [string]$Master, [string]$Mount, [string]$Extra = '', [switch]$NoCopy) {
    $imgPath = Join-Path $RUN "$Name.chonk"
    if (-not $NoCopy) { Copy-Item (Join-Path $IMG $Master) $imgPath -Force }
    $evt = "Local\r5-$Name"
    if ($Extra -match '--stop-event\s+(\S+)') { $evt = $Matches[1] } else { $Extra = "$Extra --stop-event $evt" }
    $out = Join-Path $RUN "$Name.out"; $err = Join-Path $RUN "$Name.err"
    Remove-Item $out, $err -ErrorAction SilentlyContinue
    $p = Start-Process $SERVE -ArgumentList "`"$imgPath`" $Mount $Extra" -RedirectStandardOutput $out `
        -RedirectStandardError $err -PassThru -WindowStyle Hidden
    $null = $p.Handle   # keeps the handle so ExitCode is readable after exit
    $ready = $false
    for ($i = 0; $i -lt 150; $i++) {
        Start-Sleep -Milliseconds 200
        if ((Get-Content $out -ErrorAction SilentlyContinue) -match '^READY') { $ready = $true; break }
        if ($p.HasExited) { break }
    }
    Say "`$ serve `"$imgPath`" $Mount $Extra"
    Get-Content $out -ErrorAction SilentlyContinue | ForEach-Object { Say "  | $_" }
    Get-Content $err -ErrorAction SilentlyContinue | Select-Object -First 5 | ForEach-Object { Say "  ! $_" }
    if (-not $ready) { Say "  -> not ready (exited=$($p.HasExited), exit code=$(if ($p.HasExited) { $p.ExitCode }))" }
    $script:live[$Name] = @{ Proc = $p; Event = $evt }
    return $ready
}

# Ends serve through its stop event; prints the exit code, time and the counters line.
function Stop-Serve([string]$Name) {
    $h = $script:live[$Name]
    if ($null -eq $h) { return }
    $p = $h.Proc
    if (-not $p.HasExited) {
        $t = Get-Date
        try { [System.Threading.EventWaitHandle]::OpenExisting($h.Event).Set() | Out-Null } catch { Say "  stop event: $($_.Exception.Message)" }
        $done = $p.WaitForExit(15000)
        Say ("serve ${Name}: exited={0} code={1} after {2:N2} s" -f $done, $(if ($done) { $p.ExitCode }), ((Get-Date) - $t).TotalSeconds)
        if (-not $done) { Say "STUCK $($p.Id): serve did not exit; not killed (D7 W1). Stop and report."; return }
    } else {
        Say "serve ${Name}: had already exited, code=$($p.ExitCode)"
    }
    $out = Join-Path $RUN "$Name.out"
    Get-Content $out | Where-Object { $_ -match 'STOPPING|counters|CLOSED|serve:' } | ForEach-Object { Say "  | $_" }
    $script:live.Remove($Name)
}

function Stop-All { foreach ($n in @($script:live.Keys)) { Stop-Serve $n } }

function Show-Err([string]$Name, [int]$Tail = 15) {
    $err = Join-Path $RUN "$Name.err"
    if (Test-Path $err) {
        $n = (Get-Content $err | Measure-Object).Count
        Say "serve ${Name} stderr: $n lines; last ${Tail}:"
        Get-Content $err -Tail $Tail | ForEach-Object { Say "  ! $_" }
    }
}
