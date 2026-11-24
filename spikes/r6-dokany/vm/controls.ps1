<#
 r6 step 1 controls (plan D8, K2): winfsp-tests one test per process on a control, as r5's per-test loop
 (stress.ps1:63-85): root emptied before each test (r5's clean.cmd), each test bounded.

   powershell -NoProfile -ExecutionPolicy Bypass -File controls.ps1 -Target dokan-memfs|dokan-mirror|ntfs [-Smoke]

   dokan-memfs   Dokany's memfs sample, `memfs.exe /l N` (case-sensitive by its source)
   dokan-mirror  Dokany's mirror sample over a new empty NTFS dir, `mirror.exe /r <R6>\mirror-root /l O`
   ntfs          a new empty NTFS dir <R6>\ntfs-ctl, no mount
   -Smoke        (dokan-memfs only, setup.ps1 -Phase e) instead of the tests: dir, 1 MiB write/read/hash

 The sample is started by this script and always stopped by it, through `dokanctl /u <letter>` (bounded),
 never by a kill. A test that outlives its bound is recorded as `TIMEOUT` and left running (it ends with the
 mount, checked after the stop, as r5). Any other STUCK (clean, dir, unmount, gone check) stops the run.
 Prints `PASS LIST <target> (n): ...` and `FAIL LIST <target> (n): ...`.
#>
param(
    [Parameter(Mandatory)][ValidateSet('dokan-memfs', 'dokan-mirror', 'ntfs')][string]$Target,
    [switch]$Smoke,
    [int]$PerTestBoundSec = 60
)
$ErrorActionPreference = 'Continue'
. (Join-Path $PSScriptRoot '..\..\r5-winfsp\vm\lib.ps1')      # Say, Bnd, BndPs, Wait-Gone (r5's, unchanged)
$R6      = Join-Path $env:USERPROFILE 'r6'
$RUN     = Join-Path $R6 "run1\$Target"
$BOUNDED = Join-Path $PSScriptRoot 'bounded.ps1'
$R5VM    = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..\r5-winfsp\vm'))
$CLEAN   = Join-Path $R5VM 'clean.cmd'
$IO      = Join-Path $R5VM 'mountio.ps1'
$WT      = Join-Path $R5 'tools\winfsp-tests\winfsp-tests-x64.exe'
$env:PATH = 'C:\Program Files (x86)\WinFsp\bin;' + $env:PATH   # winfsp-tests imports winfsp-x64.dll statically
New-Item -ItemType Directory -Force $RUN | Out-Null
$APP = @(foreach ($k in 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*') {
    Get-ItemProperty $k -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName -like 'Dokan*' -and $_.AppLocation } | ForEach-Object { $_.AppLocation } }) | Select-Object -First 1
$DOKANCTL = if ($APP) { Join-Path $APP 'dokanctl.exe' } else { '' }
Say "=== controls $Target smoke=$Smoke at $([DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')); AppLocation=$APP"

switch ($Target) {
    'dokan-memfs'  { $Letter = 'N:'; $Exe = Join-Path $APP 'sample\memfs\memfs.exe'; $ArgStr = '/l N'; $Root = 'N:' }
    'dokan-mirror' { $Letter = 'O:'; $Exe = Join-Path $APP 'sample\mirror\mirror.exe'; $MR = Join-Path $R6 'mirror-root'; $ArgStr = "/r $MR /l O"; $Root = 'O:' }
    'ntfs'         { $Letter = ''; $Root = Join-Path $R6 'ntfs-ctl' }
}

# A control's directory must be new or empty: clean.cmd empties it, so never point it at anything else.
foreach ($d in @($MR, $(if ($Target -eq 'ntfs') { $Root })) | Where-Object { $_ }) {
    if (Test-Path $d) {
        if (@(Get-ChildItem -Force $d).Count) { Say "STOP: $d exists and is not empty"; exit 1 }
    } else { New-Item -ItemType Directory $d | Out-Null }
    Say "control dir ${d}: empty"
}

$sample = $null
function Stop-Sample {
    if ($null -eq $script:sample) { return $true }
    $v = Bnd 'dokanctl-u' 30 $DOKANCTL "/u $($Letter.TrimEnd(':'))"
    if ($v -like 'STUCK*') { Say "STUCK $($v): dokanctl /u did not return; sample left running, not killed. Stop and report."; return $false }
    $done = $script:sample.WaitForExit(15000)
    Say "sample pid $($script:sample.Id) exited=$done$(if ($done) { " code=$($script:sample.ExitCode)" })"
    Get-Content (Join-Path $RUN 'sample.out'), (Join-Path $RUN 'sample.err') -ErrorAction SilentlyContinue | Select-Object -Last 8 | ForEach-Object { Say "  sample| $_" }
    if (-not $done) { Say "STUCK $($script:sample.Id): sample did not exit after dokanctl /u; not killed. Stop and report."; return $false }
    $gone = Wait-Gone $Letter
    $script:sample = $null
    return $gone
}

if ($Letter) {
    if (-not $APP -or -not (Test-Path $Exe) -or -not (Test-Path $DOKANCTL)) { Say "STOP: Dokan files missing (exe=$Exe dokanctl=$DOKANCTL)"; exit 1 }
    if (-not (Wait-Gone $Letter 1)) { Say "STOP: $Letter is in use"; exit 1 }
    $sample = Start-Process $Exe -ArgumentList $ArgStr -RedirectStandardOutput (Join-Path $RUN 'sample.out') `
        -RedirectStandardError (Join-Path $RUN 'sample.err') -PassThru -WindowStyle Hidden
    $null = $sample.Handle
    Say "started $Exe $ArgStr pid=$($sample.Id)"
    $t = Get-Date; $up = $false
    while (-not $up -and -not $sample.HasExited -and ((Get-Date) - $t).TotalSeconds -lt 30) {
        $v = & $BOUNDED -TimeoutSec 5 -Out (Join-Path $RUN 'up.txt') -Cmd $PSF -ArgList "$PSARGS `"$(Join-Path $R5VM 'testpath.ps1')`" -Drive $Letter" -WorkDir $R6
        if ($v -like 'STUCK*') { Say "STUCK checking $Letter ($v): stop and report"; exit 4 }
        $up = (Get-Content (Join-Path $RUN 'up.txt') -ErrorAction SilentlyContinue) -match 'True'
        if (-not $up) { Start-Sleep -Milliseconds 250 }
    }
    Say ("$Letter mounted: $up after {0:N1} s (sample exited=$($sample.HasExited))" -f ((Get-Date) - $t).TotalSeconds)
    if (-not $up) {
        Get-Content (Join-Path $RUN 'sample.out'), (Join-Path $RUN 'sample.err') -ErrorAction SilentlyContinue | Select-Object -Last 20 | ForEach-Object { Say "  sample| $_" }
        if (-not $sample.HasExited) { Stop-Sample | Out-Null }
        Say "STOP: $Target did not mount"; exit 1
    }
    Bnd 'dokanctl-l' 10 $DOKANCTL '/l' | Out-Null
}

$code = 0
if ($Smoke) {
    $v1 = Bnd 'dir' 10 'cmd.exe' "/c dir $Root\"
    $v2 = if ($v1 -notlike 'STUCK*') { Bnd 'io' 30 $PSF "$PSARGS `"$IO`" -Drive $Root" } else { 'skipped' }
    if ($v1 -like 'STUCK*' -or $v2 -like 'STUCK*') { Say 'STUCK on the mount: sample left running, not stopped. Stop and report.'; exit 4 }
    if ($v2 -ne 'EXIT 0') { $code = 1 }
} else {
    # The list first, from the root it runs on (as r5).
    Bnd 'wtlist' 60 $WT '--external --resilient --list' "$Root\" | Out-Null
    $tests = @(Get-Content (Join-Path $RUN 'wtlist.txt') | Where-Object { $_ -match '^[a-z0-9_]+$' })
    Say "winfsp-tests --list: $($tests.Count) tests"
    $pass = @(); $fail = @(); $hung = @()
    foreach ($tn in $tests) {
        $cl = Join-Path $RUN 'clean.txt'
        $v = & $BOUNDED -TimeoutSec 60 -Out $cl -Cmd 'cmd.exe' -ArgList "/c `"$CLEAN`" $Root" -WorkDir $R6
        $left = @(Get-Content $cl -ErrorAction SilentlyContinue | Where-Object { $_ })
        if ($v -like 'STUCK*') { Say "STUCK cleaning $Root before $tn ($v): stop and report"; exit 4 }
        if ($v -ne 'EXIT 0' -or $left.Count) { Say "  clean before $tn -> $v; left: $($left -join ',')" }
        $out = Join-Path $RUN "wt-$tn.txt"
        $t = Get-Date
        $v = & $BOUNDED -TimeoutSec $PerTestBoundSec -Out $out -Cmd $WT -ArgList "--external --resilient $tn" -WorkDir "$Root\"
        $sec = [math]::Round(((Get-Date) - $t).TotalSeconds, 1)
        $lines = @(Get-Content $out -ErrorAction SilentlyContinue) + @(Get-Content "$out.err" -ErrorAction SilentlyContinue | ForEach-Object { "[stderr] $_" })
        if ($v -like 'STUCK*') {
            $fail += $tn; $hung += $v
            Say "  FAIL ${tn}: TIMEOUT after $PerTestBoundSec s ($v); process left running"
        } elseif ($v -eq 'EXIT 0' -and [bool]($lines -match ' OK \d')) {
            $pass += $tn; Say "  PASS $tn ($sec s)"
        } else {
            $fail += $tn; Say "  FAIL ${tn}: $v ($sec s)"
        }
        if ($v -ne 'EXIT 0' -or -not ($lines -match ' OK \d')) { $lines | Select-Object -Last 4 | ForEach-Object { Say "    | $_" } }
    }
    Say "PASS LIST $Target ($($pass.Count)): $($pass -join ',')"
    Say "FAIL LIST $Target ($($fail.Count)): $($fail -join ',')"
    $script:hungList = $hung
}

if (-not (Stop-Sample)) { exit 4 }
foreach ($h in @($script:hungList)) {
    if (-not $h) { continue }
    $hp = [int](($h -split ' ')[1]); $t = Get-Date
    while ((Get-Process -Id $hp -ErrorAction SilentlyContinue) -and ((Get-Date) - $t).TotalSeconds -lt 60) { Start-Sleep -Milliseconds 200 }
    $still = [bool](Get-Process -Id $hp -ErrorAction SilentlyContinue)
    Say "timed-out test pid $hp still running 60 s after the stop: $still"
    if ($still) { $code = 4 }
}
if ($Target -ne 'ntfs') {
    $leftover = @(Get-Process -Name memfs, mirror -ErrorAction SilentlyContinue)
    Say "memfs/mirror processes left: $($leftover.Count)"
}
Say "CONTROLS $Target END code=$code"
exit $code
