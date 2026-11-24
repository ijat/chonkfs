<#
 r6 per-test runner (step 3 on): mounts a fresh copy of an image with the layer's serve binary, reads
 MaximumComponentLength back with GetVolumeInformationW (it must equal the cap the serve was started with, else the
 run stops), then runs the named winfsp-tests one process each (r5's per-test rules: the root emptied before each test,
 each test bounded, a hung test left running and recorded as TIMEOUT), stops serve through its event, and prints
 raw results. Run `preflight.ps1 -Letters X` first (D12).

   powershell -NoProfile -ExecutionPolicy Bypass -File pertest.ps1 -Layer winfsp|dokany -Mapping v1|v2
       -Tests create_namelen_test,querydir_namelen_test [-Extra '--name-cap 85'] [-Tag cap85] [-Mount X:] [-Master plain.chonk]

 Prints `PT <layer> <mapping> <tag>: PASS|FAIL|TIMEOUT <test> ...` per test and `PT RESULT ...` at the end.
#>
param(
    [Parameter(Mandatory)][ValidateSet('winfsp','dokany')][string]$Layer,
    [Parameter(Mandatory)][ValidateSet('v1','v2')][string]$Mapping,
    [Parameter(Mandatory)][string[]]$Tests,
    [string]$Extra = '',
    [string]$Tag = '',
    [string]$Mount = 'X:',
    [string]$Master = 'plain.chonk',
    [int]$PerTestBoundSec = 60
)
. (Join-Path $PSScriptRoot 'lib.ps1')
Use-Layer $Layer $Mapping
# -File passes `a,b,c` as one string; split it so both call forms work.
$Tests = @($Tests | ForEach-Object { $_ -split '[,\s]+' } | Where-Object { $_ -ne '' })
$MP = $Mount.TrimEnd('\'); $ROOT = "$MP\"
if (-not $Tag) { $Tag = if ($Extra -match '--name-cap\s+(\d+)') { "cap$($Matches[1])" } else { 'default' } }
$name = "pt-$Layer-$Mapping-$Tag"
$WT = Join-Path $R5 'tools\winfsp-tests\winfsp-tests-x64.exe'
$env:PATH = 'C:\Program Files (x86)\WinFsp\bin;' + $env:PATH   # winfsp-tests imports winfsp-x64.dll statically
Say "=== pertest $name tests=$($Tests.Count) extra='$Extra' at $([DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')); serve=$SERVE"

function Run-OnMount([string]$Tag2, [int]$Sec, [string]$Exe, [string]$ArgStr) {
    $out = Join-Path $RUN "$name-$Tag2.txt"
    Remove-Item $out, "$out.err" -ErrorAction SilentlyContinue
    $t = Get-Date
    try { $v = & $BOUNDED -TimeoutSec $Sec -Out $out -Cmd $Exe -ArgList $ArgStr -WorkDir $ROOT } catch { $v = "ERROR $($_.Exception.Message)" }
    $lines = @(); if (Test-Path $out) { $lines = @(Get-Content $out) }
    if ((Test-Path "$out.err") -and (Get-Item "$out.err").Length -gt 0) { $lines += @(Get-Content "$out.err" | ForEach-Object { "[stderr] $_" }) }
    return @{ Verdict = "$v"; Sec = [math]::Round(((Get-Date) - $t).TotalSeconds, 1); Lines = $lines }
}

$hung = @(); $pass = @(); $fail = @(); $code = 0
try {
    if (-not (Start-Serve $name $Master $MP $Extra)) { Say "PT RESULT $name serve-did-not-start"; Stop-All; exit 3 }
    if (-not (Test-VolumeCap $MP $Extra)) { Say "PT RESULT $name CAP-READBACK-MISMATCH: stopping, no test run"; $code = 6; throw 'cap' }
    foreach ($tn in $Tests) {
        $cl = Run-OnMount 'clean' 60 'cmd.exe' "/c `"$PSScriptRoot\clean.cmd`" $MP"
        if ($cl.Verdict -like 'STUCK*') { Say "STUCK cleaning $MP ($($cl.Verdict)): stop and report (D7)"; $code = 4; throw 'stuck' }
        if ($cl.Verdict -ne 'EXIT 0' -or @($cl.Lines | Where-Object { $_ }).Count) { Say "  clean before $tn -> $($cl.Verdict); left: $($cl.Lines -join ',')" }
        $r = Run-OnMount "wt-$tn" $PerTestBoundSec $WT "--external --resilient $tn"
        if ($r.Verdict -like 'STUCK*') {
            $fail += $tn; $hung += $r.Verdict
            Say "PT $Layer $Mapping ${Tag}: TIMEOUT $tn after $PerTestBoundSec s ($($r.Verdict)); left running, ends with the mount"
        } elseif ($r.Verdict -eq 'EXIT 0' -and [bool]($r.Lines -match ' OK \d')) {
            $pass += $tn; Say "PT $Layer $Mapping ${Tag}: PASS $tn ($($r.Sec) s)"
        } else {
            $fail += $tn; Say "PT $Layer $Mapping ${Tag}: FAIL $tn $($r.Verdict) ($($r.Sec) s)"
        }
        if ($r.Verdict -ne 'EXIT 0' -or -not ($r.Lines -match ' OK \d')) {
            $r.Lines | Where-Object { $_ -match 'ASSERT|assert|Assert' } | Select-Object -First 3 | ForEach-Object { Say "    assert| $_" }
            $r.Lines | Select-Object -Last 4 | ForEach-Object { Say "    | $_" }
        }
    }
} catch { if ($code -eq 0) { Say "ERROR $($_.Exception.Message)"; $code = 1 } }
finally {
    $p = $script:live[$name]
    Stop-All
    $gone = Wait-Gone $MP
    foreach ($h in $hung) {
        $hp = [int](($h -split ' ')[1]); $t = Get-Date
        while ((Get-Process -Id $hp -ErrorAction SilentlyContinue) -and ((Get-Date) - $t).TotalSeconds -lt 120) { Start-Sleep -Milliseconds 200 }
        Say "hung winfsp-tests pid $hp still running after the stop: $([bool](Get-Process -Id $hp -ErrorAction SilentlyContinue))"
    }
    Show-Err $name 8
    Say "PT RESULT $name pass=$($pass.Count) fail=$($fail.Count): PASS [$($pass -join ',')] FAIL [$($fail -join ',')]; mount gone=$gone; image=$(Join-Path $RUN "$name.chonk")"
}
exit $code
