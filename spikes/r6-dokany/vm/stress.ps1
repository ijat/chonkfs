<#
 r6 stress round, one per run (the VM to ourselves; r5's stress.ps1 with a layer and a mapping version):
   powershell -NoProfile -ExecutionPolicy Bypass -File stress.ps1 -Layer winfsp|dokany -Mapping v1|v2 -Round <n> [-FsxOps 10000] [-Mount X:]
 Mounts a fresh copy of plain.chonk with the layer's serve binary on X:, then runs on it, every command bounded (D7 W3):
   1. winfsp-tests (--external --resilient, cwd = the mount), the whole default set in one process; if that
      does not end with COMPLETE, every test of `--list` again in a process of its own (a failed ASSERT
      ends a whole run, so a single process cannot list the failures);
   2. fsx.exe: 4 seeds x -N <FsxOps> ops, then WinFsp's own two invocations;
 reads serve's peak working set, stops serve through its stop event (never a kill, D7 W1), and prints the
 raw results; every RESULT line names layer, mapping and round. serve runs with --sample-live-ms (D6 b): its
 `live peak=... image peak=...` line at the stop gives L_peak, and the RESULT line `image bound` judges the image
 file against 10 x L_peak + 4 MiB ("within 10 x peak L + 4 MiB", weaker than C7: L_peak >= the live L at any moment). The image copy stays in
 <R6>\run\<layer>-<mapping>-r<n>.chonk for the Mac's `chonkfs check`.
#>
param(
    [Parameter(Mandatory)][ValidateSet('winfsp','dokany')][string]$Layer,
    [Parameter(Mandatory)][ValidateSet('v1','v2')][string]$Mapping,
    [Parameter(Mandatory)][int]$Round,
    [string]$Mount = 'X:',
    [int]$FsxOps = 10000,
    [int]$TestsBoundSec = 900,
    [int]$FsxBoundSec = 600,
    [int]$PerTestBoundSec = 60,
    [int]$SampleLiveMs = 1000,
    [string]$Master = 'plain.chonk'
)
. (Join-Path $PSScriptRoot 'lib.ps1')
Use-Layer $Layer $Mapping
$MP = $Mount.TrimEnd('\')
$ROOT = "$MP\"
$RTAG = "layer=$Layer mapping=$Mapping round=$Round"
$WT  = Join-Path $R5 'tools\winfsp-tests\winfsp-tests-x64.exe'
$FSX = Join-Path $R5 'tools\secfs.test\fstools\src\fsx\fsx.exe'
# winfsp-tests imports winfsp-x64.dll statically: this process's PATH (not the system's) finds it.
$env:PATH = 'C:\Program Files (x86)\WinFsp\bin;' + $env:PATH
$name = "$Layer-$Mapping-r$Round"
$start = Get-Date
$free0 = [math]::Round((Get-PSDrive C).Free / 1GB, 2)
Say "=== $RTAG at $($start.ToString('s')); free C: $free0 GB; serve=$SERVE"

# Runs one bounded command with cwd on the mount; returns @{Verdict; Sec; Lines}.
function Run-OnMount([string]$Tag, [int]$Sec, [string]$Exe, [string]$ArgStr, [string]$Wd = $ROOT) {
    $out = Join-Path $RUN "$name-$Tag.txt"
    Remove-Item $out, "$out.err" -ErrorAction SilentlyContinue
    $t = Get-Date
    try { $v = & $BOUNDED -TimeoutSec $Sec -Out $out -Cmd $Exe -ArgList $ArgStr -WorkDir $Wd }
    catch { $v = "ERROR $($_.Exception.Message)" }
    $lines = @(); if (Test-Path $out) { $lines = @(Get-Content $out) }
    if ((Test-Path "$out.err") -and (Get-Item "$out.err").Length -gt 0) { $lines += @(Get-Content "$out.err" | ForEach-Object { "[stderr] $_" }) }
    return @{ Verdict = "$v"; Sec = [math]::Round(((Get-Date) - $t).TotalSeconds, 1); Lines = $lines }
}

function Serve-State { $p = $script:live[$name].Proc; $p.Refresh(); "serve exited=$($p.HasExited)$(if ($p.HasExited) { ' code=' + $p.ExitCode })" }
try {
$extra = "--sample-live-ms $SampleLiveMs"
if (-not (Start-Serve $name $Master $MP $extra)) { Say "RESULT $RTAG serve-did-not-start"; Stop-All; exit 3 }
# D3: the advertised name cap, read back before any test.
if (-not (Test-VolumeCap $MP $extra)) { Say "RESULT $RTAG volume-cap-mismatch"; Stop-All; exit 3 }

# ---- 1. winfsp-tests
# The list first: a run that ends in a failed ASSERT crashes the process (0xC0000409), and a list taken
# right after it came back empty once.
$list = Run-OnMount 'wtlist' 60 $WT '--external --resilient --list'
$tests = @($list.Lines | Where-Object { $_ -match '^[a-z0-9_]+$' })
Say "winfsp-tests --external --resilient --list: $($list.Verdict), $($tests.Count) tests"
$whole = Run-OnMount 'wt' $TestsBoundSec $WT '--external --resilient'
$ok = @($whole.Lines | Where-Object { $_ -match ' OK \d+\.\d+s$' }).Count
$complete = [bool]($whole.Lines -match '^--- COMPLETE ---')
Say (Serve-State)
Say "winfsp-tests whole set: $($whole.Verdict) in $($whole.Sec) s; OK lines=$ok; COMPLETE=$complete"
if ($whole.Verdict -like 'STUCK*') { Say "STUCK in winfsp-tests: stop and report (D7); serve left running, not killed"; exit 4 }
$failed = @(); $hung = @()
if (-not ($whole.Verdict -eq 'EXIT 0' -and $complete)) {
    Say "--- whole set did not complete cleanly; last 12 lines:"
    $whole.Lines | Select-Object -Last 12 | ForEach-Object { Say "  | $_" }
    Say "--- per-test rerun of $($tests.Count) tests, one process each (each <= $PerTestBoundSec s, root cleaned before each)"
    foreach ($tn in $tests) {
        # A test that aborts leaves its files behind and the tests assume an empty root: clean it first.
        $cl = Run-OnMount "clean" 60 'cmd.exe' "/c $PSScriptRoot\clean.cmd $MP"
        if ($cl.Verdict -ne 'EXIT 0' -or @($cl.Lines | Where-Object { $_ }).Count -gt 0) { Say "  clean before $tn -> $($cl.Verdict); left: $($cl.Lines -join ',')" }
        if ($cl.Verdict -like 'STUCK*') { Say "STUCK cleaning $MP ($($cl.Verdict)): stop and report (D7)"; exit 4 }
        $r = Run-OnMount "wt-$tn" $PerTestBoundSec $WT "--external --resilient $tn"
        if ($r.Verdict -like 'STUCK*') {
            # The test process waits on its own (a notification that never comes); the server is alive and
            # answered the cleaner. Not killed (W1/W3): it ends with the mount at the stop; checked after.
            $failed += $tn; $hung += $r.Verdict
            Say ("  FAIL {0}: TIMEOUT after {1} s ({2}); process left running, ends with the mount" -f $tn, $PerTestBoundSec, $r.Verdict)
            $r.Lines | Select-Object -Last 4 | ForEach-Object { Say "    | $_" }
            continue
        }
        $good = ($r.Verdict -eq 'EXIT 0') -and [bool]($r.Lines -match ' OK \d')
        if ($good) { Say ("  PASS {0} ({1} s)" -f $tn, $r.Sec) }
        else {
            $failed += $tn
            Say ("  FAIL {0}: {1} ({2} s)" -f $tn, $r.Verdict, $r.Sec)
            $r.Lines | Select-Object -Last 4 | ForEach-Object { Say "    | $_" }
        }
    }
    Say "RESULT $RTAG winfsp-tests-per-test: tests=$($tests.Count) failed=$($failed.Count): $($failed -join ',')"
} else {
    Say "RESULT $RTAG winfsp-tests: whole set passed, OK=$ok"
}

# ---- 2. fsx
$fsxRows = @()
function Run-Fsx([string]$Label, [string]$ArgStr) {
    $r = Run-OnMount "fsx-$Label" $FsxBoundSec $FSX $ArgStr
    $last = ($r.Lines | Where-Object { $_ -match 'completed A-OK|All operations|mismatch|BAD|error|Error' } | Select-Object -Last 2) -join ' // '
    if ($r.Verdict -like 'STUCK*') { Say "STUCK in fsx $Label ($($r.Verdict)): stop and report (D7)"; exit 4 }
    $pass = ($r.Verdict -eq 'EXIT 0') -and [bool]($r.Lines -match 'completed A-OK')
    Say ("fsx {0}: args [{1}] -> {2} in {3} s; {4}; {5}" -f $Label, $ArgStr, $r.Verdict, $r.Sec, $(if ($pass) { 'PASS' } else { 'FAIL' }), $last)
    if (-not $pass) { $r.Lines | Select-Object -Last 8 | ForEach-Object { Say "    | $_" } }
    $script:fsxRows += "$Label=$(if ($pass) { 'PASS' } else { 'FAIL' })"
}
foreach ($i in 1..4) { $seed = $Round * 1000 + $i; Run-Fsx "seed$seed" "-S $seed -N $FsxOps test xxxxxx" }
Run-Fsx 'winfsp-1' '-N 5000 test xxxxxx'
Run-Fsx 'winfsp-2-stream' '-f foo -N 5000 test xxxxxx'
Say "RESULT $RTAG fsx: $($fsxRows -join ' ')"

# ---- 3. peak working set, stop, report
$p = $script:live[$name].Proc
$p.Refresh()
Say ("RESULT $RTAG serve peak working set: {0:N1} MiB (PeakWorkingSet64 via Get-Process, read before the stop); current {1:N1} MiB" -f ($p.PeakWorkingSet64 / 1MB), ($p.WorkingSet64 / 1MB))
$tStop = Get-Date
Stop-Serve $name
$stopSec = [math]::Round(((Get-Date) - $tStop).TotalSeconds, 2)
if ($script:live.ContainsKey($name)) { Say "RESULT $RTAG STUCK serve stop (pid $($p.Id)); not killed (D7); stop and report"; exit 4 }
$gone = Wait-Gone $MP
$stuckAlive = @()
foreach ($h in $hung) {
    $pid2 = [int](($h -split ' ')[1]); $t = Get-Date
    while ((Get-Process -Id $pid2 -ErrorAction SilentlyContinue) -and ((Get-Date) - $t).TotalSeconds -lt 180) { Start-Sleep -Milliseconds 200 }
    $alive = [bool](Get-Process -Id $pid2 -ErrorAction SilentlyContinue)
    if ($alive) { $stuckAlive += $pid2 }
    Say ("hung winfsp-tests pid {0} still running {1:N1} s after the stop: {2}" -f $pid2, ((Get-Date) - $t).TotalSeconds, $alive)
}
Say "RESULT $RTAG stuck test clients: hung=$($hung.Count) still-alive-after-wait=$($stuckAlive.Count) $($stuckAlive -join ',')"
$imgFile = Join-Path $RUN "$name.chonk"
$imgLen = (Get-Item $imgFile).Length
$sampleLine = (Get-Content (Join-Path $RUN "$name.out") | Where-Object { $_ -match 'live peak=' } | Select-Object -Last 1)
if ($sampleLine -match 'live peak=(\d+) image peak=(\d+) samples=(\d+)') {
    $lp = [int64]$Matches[1]; $ip = [int64]$Matches[2]; $ns = [int64]$Matches[3]
    $bound = 10 * $lp + 4MB
    Say ("RESULT $RTAG image bound: image file {0:N0} B ({1:N2} GiB); sampled image peak {2:N0} B; L_peak {3:N0} B ({4:N1} KiB) over {5} samples; 10 x L_peak + 4 MiB = {6:N0} B; within 10 x peak L + 4 MiB: {7}" -f $imgLen, ($imgLen / 1GB), $ip, $lp, ($lp / 1KB), $ns, $bound, ($imgLen -le $bound))
} else { Say "RESULT $RTAG image bound: NO live peak line in $name.out (sampler off?) image file $imgLen B" }
Show-Err $name 8
$wall = [math]::Round(((Get-Date) - $start).TotalSeconds, 0)
Say "RESULT $RTAG wall=$wall s; stop=$stopSec s; mount gone=$gone; image=$(Join-Path $RUN "$name.chonk"); free C: $([math]::Round((Get-PSDrive C).Free / 1GB, 2)) GB"
} finally { Stop-All }
