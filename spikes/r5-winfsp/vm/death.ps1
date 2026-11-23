<#
 r5 step 3 (b), the daemon-death test (user answer Q4: exactly one TerminateProcess of a serving spike process,
 on the Windows test VM, here). Run once:
   powershell -NoProfile -ExecutionPolicy Bypass -File death.ps1 [-DryRunDir <ntfs dir>]
 With -DryRunDir the writer and reader run against that plain NTFS directory and nothing is killed (script check).
 Otherwise: mounts a fresh copy of plain.chonk on X:, starts a writer (appends to X:\w.bin) and a reader (holds a
 handle on X:\), waits for both to report READY plus 3 s of traffic, then `taskkill /F /PID <serve>` (the one
 TerminateProcess), and watches, every command bounded (D7 W3): mount gone (time since the kill), what the writer
 and the reader see and when, the WinFsp/launcher state. Any hang: prints STUCK <pid>, stops, no retry, no reboot.
#>
param([string]$DryRunDir = '')
. (Join-Path $PSScriptRoot 'lib.ps1')
if (-not $env:R5_SERVE) { $SERVE = Join-Path $R5 'src\spikes\r5-winfsp\target\release\serve.exe' }
$LCT = 'C:\Program Files (x86)\WinFsp\bin\launchctl-x64.exe'
$dry = $DryRunDir -ne ''
$wlog = Join-Path $RUN 'death-writer.txt'; $rlog = Join-Path $RUN 'death-reader.txt'
function Ts { [DateTime]::UtcNow.ToString('HH:mm:ss.fff') }
$mp = if ($dry) { $DryRunDir } else { 'X:' }
Say "=== death test $(if ($dry) { '(DRY RUN, no kill)' } else { '(the one TerminateProcess)' }) at $(Ts) UTC; free C: $([math]::Round((Get-PSDrive C).Free / 1GB, 2)) GB"
try {
    $serveProc = $null
    if (-not $dry) {
        if (-not (Start-Serve 'death' 'plain.chonk' 'X:')) { Say 'serve did not start'; exit 3 }
        $serveProc = $script:live['death'].Proc
        Say "serve pid=$($serveProc.Id)"
    }
    $target = if ($dry) { Join-Path $mp 'w.bin' } else { 'X:\w.bin' }
    $w = Start-Process powershell.exe -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File `"$PSScriptRoot\dd-writer.ps1`" -Path `"$target`" -Log `"$wlog`"" -PassThru -WindowStyle Hidden
    $r = Start-Process powershell.exe -ArgumentList "-NoProfile -ExecutionPolicy Bypass -File `"$PSScriptRoot\dd-reader.ps1`" -Dir `"$mp`" -Log `"$rlog`"" -PassThru -WindowStyle Hidden
    $null = $w.Handle; $null = $r.Handle
    for ($i = 0; $i -lt 150; $i++) {
        Start-Sleep -Milliseconds 200
        if ((Test-Path $wlog) -and (Test-Path $rlog) -and ((Get-Content $wlog -ErrorAction SilentlyContinue) -match 'READY') -and ((Get-Content $rlog -ErrorAction SilentlyContinue) -match 'READY')) { break }
    }
    Say "writer pid=$($w.Id) reader pid=$($r.Id); logs:"
    Get-Content $wlog | ForEach-Object { Say "  writer| $_" }
    Get-Content $rlog | ForEach-Object { Say "  reader| $_" }
    # A kill with a client that never started would waste the one TerminateProcess (it did once: an argument
    # ending in a backslash swallowed the next one): both must be READY with traffic logged, or nothing is killed.
    $ready = ((Get-Content $wlog -ErrorAction SilentlyContinue) -match 'READY') -and ((Get-Content $rlog -ErrorAction SilentlyContinue) -match 'READY')
    if (-not $ready) { Say 'ABORT: writer and reader are not both READY; nothing was killed'; exit 5 }
    Start-Sleep -Seconds 3
    Say "before the kill: writer log lines=$((Get-Content $wlog).Count), reader log lines=$((Get-Content $rlog).Count); writer exited=$($w.HasExited) reader exited=$($r.HasExited)"
    if (-not $dry -and ($w.HasExited -or $r.HasExited)) { Say 'ABORT: a client exited before the kill; nothing was killed'; exit 5 }
    if ($dry) {
        Say 'dry run: waiting for writer and reader to end by themselves (MaxSec 60) is skipped; they are ended by the 60 s limit'
        $null = $w.WaitForExit(70000); $null = $r.WaitForExit(70000)
        Get-Content $wlog | Select-Object -Last 4 | ForEach-Object { Say "  writer| $_" }
        Get-Content $rlog | Select-Object -Last 4 | ForEach-Object { Say "  reader| $_" }
        exit 0
    }

    # ---- the one TerminateProcess
    $t0 = [DateTime]::UtcNow
    $kill = & taskkill.exe /F /PID $serveProc.Id 2>&1
    $t1 = [DateTime]::UtcNow
    Say "$(Ts) taskkill /F /PID $($serveProc.Id): $kill (returned after $([int]($t1 - $t0).TotalMilliseconds) ms)"

    # ---- mount gone? bounded Test-Path polls, 10 s
    $gone = $false; $goneAfter = $null
    $tp = Join-Path $PSScriptRoot 'testpath.ps1'
    while (((Get-Date).ToUniversalTime() - $t0).TotalSeconds -lt 10) {
        $v = & $BOUNDED -TimeoutSec 5 -Out (Join-Path $RUN 'death-tp.txt') -Cmd $PSF -ArgList "$PSARGS `"$tp`" -Drive X:" -WorkDir $R5
        if ($v -like 'STUCK*') { Say "$(Ts) STUCK checking X: ($v): stop and report (D7); no retry, no reboot"; exit 4 }
        if ((Get-Content (Join-Path $RUN 'death-tp.txt')) -match 'False') { $gone = $true; $goneAfter = ([DateTime]::UtcNow - $t0).TotalMilliseconds; break }
        Start-Sleep -Milliseconds 100
    }
    Say "mount gone: $gone$(if ($gone) { ' after {0:N0} ms from the kill (first bounded Test-Path = False; the check itself costs about 130 ms)' -f $goneAfter })"
    $serveProc.Refresh(); Say "serve exited=$($serveProc.HasExited) code=$(if ($serveProc.HasExited) { $serveProc.ExitCode })"

    # ---- the clients: do they end (error, not hang)?
    foreach ($c in @(@{N='writer'; P=$w; L=$wlog}, @{N='reader'; P=$r; L=$rlog})) {
        $ended = $c.P.WaitForExit(15000)
        Say "$($c.N) pid=$($c.P.Id) ended=$ended$(if ($ended) { ' code=' + $c.P.ExitCode })"
        if (-not $ended) { Say "STUCK $($c.P.Id): $($c.N) did not end within 15 s of waiting; stop and report (D7), not killed"; }
        Get-Content $c.L | Select-Object -Last 10 | ForEach-Object { Say "  $($c.N)| $_" }
    }
    # a fresh call from this process, bounded
    $v = & $BOUNDED -TimeoutSec 10 -Out (Join-Path $RUN 'death-dir.txt') -Cmd 'cmd.exe' -ArgList '/c dir X:\' -WorkDir $R5
    Say "fresh 'dir X:\' $v at $(Ts): $((Get-Content (Join-Path $RUN 'death-dir.txt') -ErrorAction SilentlyContinue) -join ' ')  $((Get-Content (Join-Path $RUN 'death-dir.txt.err') -ErrorAction SilentlyContinue) -join ' ')"

    # ---- system state
    Say '--- state'
    Say "launchctl-x64 list: $((& $LCT list 2>&1) -join ' | ')"
    Bnd 'death-fltmc' 20 'fltmc.exe' 'volumes' | Out-Null
    Bnd 'death-drv' 20 $PSF "-NoProfile -ExecutionPolicy Bypass -Command `"Get-CimInstance Win32_SystemDriver | Where-Object { `$_.Name -like 'WinFsp*' } | ForEach-Object { 'driver ' + `$_.Name + ' State=' + `$_.State }; Get-PSDrive -PSProvider FileSystem | ForEach-Object { 'psdrive ' + `$_.Name + ' ' + `$_.Root }`"" | Out-Null
    Say "processes: $((Get-Process serve,winfsp-tests-x64,fsx -ErrorAction SilentlyContinue | ForEach-Object { $_.ProcessName + '#' + $_.Id }) -join ',')"
    Say "image: $(Join-Path $RUN 'death.chonk') $((Get-Item (Join-Path $RUN 'death.chonk')).Length) bytes"
} finally {
    if (-not $dry) { Say "(no Stop-All: the server is dead; a live serve would be stopped by its event)"; if ($script:live['death'] -and -not $script:live['death'].Proc.HasExited) { Stop-All } }
}
