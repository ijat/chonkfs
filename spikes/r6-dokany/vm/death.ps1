<#
 M4 step 7, the Q19 Dokany kill (user answer Q19: exactly one TerminateProcess of `serve-dokany`, on the Windows test
 VM, here). A copy of r5's vm/death.ps1 after M4 step 0 (gate with log growth and zero error lines, -Rehearse), for
 `serve-dokany --mapping v2` on `X:` (drive letter, no mount flag: D11, step 5). Run:
   powershell -NoProfile -ExecutionPolicy Bypass -File death.ps1 -DryRunDir <ntfs dir>   (clients on NTFS, no kill)
   powershell -NoProfile -ExecutionPolicy Bypass -File death.ps1 -Rehearse               (real mount, stop event, no kill)
   powershell -NoProfile -ExecutionPolicy Bypass -File death.ps1                         (the one TerminateProcess)
 The kill runs only after a passed dry run and a passed rehearsal (plan D7). The gate: over a 3 s window after both
 READY lines each client's log must grow, neither log may hold an error line (`ERR`, or the reader's
 `poll <n> GetFileInformationByHandle win32=` form), and both clients must still run; else exit 5, nothing killed.
 Differences from r5's: the mount-gone watch runs 30 s (each poll bounded to 5 s), since Dokany's request timeout
 is 15 s; if X: is still listed after it but a bounded `dir X:\` fails at once (no hang), one bounded
 `dokanctl /u X` cleans up the dead mount (as `fusermount3 -u` on Linux) and its result is printed. The state
 section reports the Dokan driver, `mountvol`, `Get-PSDrive`, `fltmc volumes`, `dokanctl /l` and the processes.
 Any hang prints STUCK <pid> and stops: no retry, no second kill, no restart, no uninstall.
#>
param([string]$DryRunDir = '', [switch]$Rehearse)
. (Join-Path $PSScriptRoot 'lib.ps1')
Use-Layer dokany v2
$DOKANCTL = Join-Path ([Environment]::GetEnvironmentVariable('DokanLibrary2', 'Machine')) 'dokanctl.exe'
$dry = $DryRunDir -ne ''
if ($dry -and $Rehearse) { Write-Host 'usage: -DryRunDir and -Rehearse exclude each other'; exit 2 }
$tag = if ($Rehearse) { 'dk-rehearse' } else { 'dk-death' }
$wlog = Join-Path $RUN "$tag-writer.txt"; $rlog = Join-Path $RUN "$tag-reader.txt"
Remove-Item $wlog, $rlog -ErrorAction SilentlyContinue
# Error lines of either client: the writer's and reader's `ERR` lines, and the reader's failed-handle-call line.
function ErrLines([string]$Log) { @(Get-Content $Log -ErrorAction SilentlyContinue | Where-Object { $_ -match '\bERR\b' -or $_ -match '^\S+ poll \d+ GetFileInformationByHandle win32=' }) }
function LineCount([string]$Log) { @(Get-Content $Log -ErrorAction SilentlyContinue).Count }
function Ts { [DateTime]::UtcNow.ToString('HH:mm:ss.fff') }
# Is X: listed by the system (mountvol or a PSDrive)? Neither call touches the volume itself.
function Listed { $mv = (& mountvol.exe 2>&1) -join "`n"; return ($mv -match '(?m)^\s*X:\\') -or [bool](Get-PSDrive -Name X -PSProvider FileSystem -ErrorAction SilentlyContinue) }
$mp = if ($dry) { $DryRunDir } else { 'X:' }
Say "=== Dokany death test $(if ($dry) { '(DRY RUN, no kill)' } elseif ($Rehearse) { '(REHEARSAL on the real mount, stop through the event, no kill)' } else { '(the one TerminateProcess)' }) at $(Ts) UTC; free C: $([math]::Round((Get-PSDrive C).Free / 1GB, 2)) GB; serve=$SERVE"
try {
    $serveProc = $null
    if (-not $dry) {
        if (-not (Start-Serve $tag 'plain.chonk' 'X:')) { Say 'serve did not start'; exit 3 }
        $serveProc = $script:live[$tag].Proc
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
    Get-Content $wlog -ErrorAction SilentlyContinue | ForEach-Object { Say "  writer| $_" }
    Get-Content $rlog -ErrorAction SilentlyContinue | ForEach-Object { Say "  reader| $_" }
    $ready = ((Get-Content $wlog -ErrorAction SilentlyContinue) -match 'READY') -and ((Get-Content $rlog -ErrorAction SilentlyContinue) -match 'READY')
    if (-not $ready) { Say 'ABORT: writer and reader are not both READY; nothing was killed'; exit 5 }
    # ---- the gate: 3 s of traffic, both logs growing, no error line, both clients running
    $w0 = LineCount $wlog; $r0 = LineCount $rlog; $tg0 = Ts
    Start-Sleep -Seconds 3
    $w1 = LineCount $wlog; $r1 = LineCount $rlog; $we = ErrLines $wlog; $re = ErrLines $rlog; $tg1 = Ts
    Say "gate window $tg0 -> ${tg1}: writer lines $w0 -> $w1, reader lines $r0 -> $r1; ERR lines writer=$($we.Count) reader=$($re.Count); writer exited=$($w.HasExited) reader exited=$($r.HasExited)"
    $we + $re | Select-Object -First 6 | ForEach-Object { Say "  err| $_" }
    $why = @()
    if ($w1 -le $w0) { $why += 'writer log did not grow' }
    if ($r1 -le $r0) { $why += 'reader log did not grow' }
    if ($we.Count -gt 0 -or $re.Count -gt 0) { $why += 'an ERR line in a client log' }
    if ($w.HasExited -or $r.HasExited) { $why += 'a client exited' }
    if ($why.Count -gt 0) { Say "ABORT: gate failed ($($why -join '; ')); nothing was killed"; exit 5 }
    Say "GATE PASS at $(Ts)"
    if ($dry) {
        Say "dry run: at the would-be kill point ($(Ts)) writer exited=$($w.HasExited) reader exited=$($r.HasExited); waiting for both to end by their own 120 s limit"
        $null = $w.WaitForExit(130000); $null = $r.WaitForExit(130000)
        Say "dry run end at $(Ts): writer exited=$($w.HasExited) reader exited=$($r.HasExited); ERR lines writer=$((ErrLines $wlog).Count) reader=$((ErrLines $rlog).Count)"
        Get-Content $wlog | Select-Object -Last 4 | ForEach-Object { Say "  writer| $_" }
        Get-Content $rlog | Select-Object -Last 4 | ForEach-Object { Say "  reader| $_" }
        exit 0
    }
    if ($Rehearse) {
        # clients on the volume about 10 s in all, then the stop event instead of the kill
        Start-Sleep -Seconds 7
        Say "rehearsal: before the stop at $(Ts): writer lines=$(LineCount $wlog) reader lines=$(LineCount $rlog); ERR writer=$((ErrLines $wlog).Count) reader=$((ErrLines $rlog).Count); writer exited=$($w.HasExited) reader exited=$($r.HasExited)"
        $ts0 = [DateTime]::UtcNow
        Stop-Serve $tag
        if ($script:live[$tag]) { Say "STUCK $($serveProc.Id): serve-dokany did not stop through its event; stop and report (D7), not killed"; exit 4 }
        Say "serve stopped through its event after $([int]([DateTime]::UtcNow - $ts0).TotalMilliseconds) ms; CLOSED CLEAN: $([bool]((Get-Content (Join-Path $RUN "$tag.out") -ErrorAction SilentlyContinue) -match 'CLOSED CLEAN'))"
        if (-not (Wait-Gone 'X:')) { Say 'X: not gone within 10 s (or STUCK above): stop and report (D7)'; exit 4 }
        $stuck = $false
        foreach ($c in @(@{N='writer'; P=$w; L=$wlog}, @{N='reader'; P=$r; L=$rlog})) {
            $ended = $c.P.WaitForExit(15000)
            Say "$($c.N) pid=$($c.P.Id) ended=$ended$(if ($ended) { ' code=' + $c.P.ExitCode })"
            if (-not $ended) { $stuck = $true; Say "STUCK $($c.P.Id): $($c.N) did not end within 15 s of waiting; stop and report (D7), not killed" }
            Get-Content $c.L | Select-Object -Last 8 | ForEach-Object { Say "  $($c.N)| $_" }
        }
        Say "image: $(Join-Path $RUN "$tag.chonk") $((Get-Item (Join-Path $RUN "$tag.chonk")).Length) bytes"
        if ($stuck) { exit 4 }
        Say "REHEARSAL PASS at $(Ts)"
        exit 0
    }

    # ---- the one TerminateProcess
    $t0 = [DateTime]::UtcNow
    $kill = & taskkill.exe /F /PID $serveProc.Id 2>&1
    $t1 = [DateTime]::UtcNow
    Say "$(Ts) taskkill /F /PID $($serveProc.Id): $kill (returned after $([int]($t1 - $t0).TotalMilliseconds) ms)"
    $stuckAny = $false

    # ---- mount gone? bounded Test-Path polls (5 s each), 30 s (Dokany's request timeout is 15 s)
    $gone = $false; $goneAfter = $null
    $tp = Join-Path $PSScriptRoot 'testpath.ps1'
    while (([DateTime]::UtcNow - $t0).TotalSeconds -lt 30) {
        $v = & $BOUNDED -TimeoutSec 5 -Out (Join-Path $RUN 'dk-death-tp.txt') -Cmd $PSF -ArgList "$PSARGS `"$tp`" -Drive X:" -WorkDir $R5
        if ($v -like 'STUCK*') { Say "$(Ts) STUCK checking X: ($v): stop and report (D7); no retry, no second kill, no restart"; exit 4 }
        if ((Get-Content (Join-Path $RUN 'dk-death-tp.txt')) -match 'False') { $gone = $true; $goneAfter = ([DateTime]::UtcNow - $t0).TotalMilliseconds; break }
        Start-Sleep -Milliseconds 100
    }
    Say "mount gone: $gone$(if ($gone) { ' after {0:N0} ms from the kill (first bounded Test-Path = False; the check itself costs about 130 ms)' -f $goneAfter } else { ' (not within 30 s)' })"
    Say "X: listed after the watch (mountvol or PSDrive): $(Listed)"
    $serveProc.Refresh(); Say "serve exited=$($serveProc.HasExited) code=$(if ($serveProc.HasExited) { $serveProc.ExitCode })"

    # ---- a dead mount still listed: one bounded dokanctl /u, only if calls on it fail at once
    if (-not $gone -and (Listed)) {
        $sw = [Diagnostics.Stopwatch]::StartNew()
        $v = & $BOUNDED -TimeoutSec 10 -Out (Join-Path $RUN 'dk-death-dir0.txt') -Cmd 'cmd.exe' -ArgList '/c dir X:\' -WorkDir $R5
        Say "$(Ts) still listed: bounded 'dir X:\' $v after $($sw.ElapsedMilliseconds) ms: $((Get-Content (Join-Path $RUN 'dk-death-dir0.txt') -ErrorAction SilentlyContinue) -join ' ')  $((Get-Content (Join-Path $RUN 'dk-death-dir0.txt.err') -ErrorAction SilentlyContinue) -join ' ')"
        if ($v -like 'STUCK*') { Say "STUCK $($v -replace 'STUCK\s*',''): a call on the dead X: hangs; no dokanctl, stop and report (D7)"; exit 4 }
        if ($v -eq 'EXIT 0') { Say 'X: still answers after the kill (dir exit 0); no dokanctl, stop and report'; exit 4 }
        $sw = [Diagnostics.Stopwatch]::StartNew()
        $v = Bnd 'dk-death-dokanctl-u' 30 $DOKANCTL '/u X'
        Say "$(Ts) dokanctl /u X (the one cleanup of a dead mount): $v after $($sw.ElapsedMilliseconds) ms"
        if ($v -like 'STUCK*') { Say "STUCK $($v -replace 'STUCK\s*',''): dokanctl /u hangs; stop and report (D7)"; exit 4 }
        $gone = Wait-Gone 'X:'
        Say "after dokanctl: X: gone=$gone; listed=$(Listed)"
    }

    # ---- the clients: do they end (error, not hang)?
    foreach ($c in @(@{N='writer'; P=$w; L=$wlog}, @{N='reader'; P=$r; L=$rlog})) {
        $ended = $c.P.WaitForExit(15000)
        Say "$($c.N) pid=$($c.P.Id) ended=$ended$(if ($ended) { ' code=' + $c.P.ExitCode })"
        if (-not $ended) { $stuckAny = $true; Say "STUCK $($c.P.Id): $($c.N) did not end within 15 s of waiting; stop and report (D7), not killed" }
        Get-Content $c.L | Select-Object -Last 10 | ForEach-Object { Say "  $($c.N)| $_" }
    }
    # a fresh call from this process, bounded
    $v = & $BOUNDED -TimeoutSec 10 -Out (Join-Path $RUN 'dk-death-dir.txt') -Cmd 'cmd.exe' -ArgList '/c dir X:\' -WorkDir $R5
    Say "fresh 'dir X:\' $v at $(Ts): $((Get-Content (Join-Path $RUN 'dk-death-dir.txt') -ErrorAction SilentlyContinue) -join ' ')  $((Get-Content (Join-Path $RUN 'dk-death-dir.txt.err') -ErrorAction SilentlyContinue) -join ' ')"
    if ($v -like 'STUCK*') { $stuckAny = $true }

    # ---- system state
    Say '--- state'
    Bnd 'dk-death-dokanctl-l' 10 $DOKANCTL '/l' | Out-Null
    Bnd 'dk-death-fltmc' 20 'fltmc.exe' 'volumes' | Out-Null
    Bnd 'dk-death-mountvol' 20 'mountvol.exe' '' | Out-Null
    Bnd 'dk-death-drv' 20 $PSF "-NoProfile -ExecutionPolicy Bypass -Command `"Get-CimInstance Win32_SystemDriver | Where-Object { `$_.Name -like 'dokan*' -or `$_.Name -like 'WinFsp*' } | ForEach-Object { 'driver ' + `$_.Name + ' State=' + `$_.State }; Get-PSDrive -PSProvider FileSystem | ForEach-Object { 'psdrive ' + `$_.Name + ' ' + `$_.Root }`"" | Out-Null
    Say "processes: $((Get-Process serve-dokany,serve-winfsp,serve,winfsp-tests-x64,fsx,memfs,mirror -ErrorAction SilentlyContinue | ForEach-Object { $_.ProcessName + '#' + $_.Id }) -join ',')"
    Say "image: $(Join-Path $RUN "$tag.chonk") $((Get-Item (Join-Path $RUN "$tag.chonk")).Length) bytes"
    if ($stuckAny) { exit 4 }
    Say "KILL RUN END at $(Ts)"
} finally {
    if (-not $dry -and $script:live[$tag] -and -not $script:live[$tag].Proc.HasExited) { Say '(a live serve is stopped through its event)'; Stop-All }
}
