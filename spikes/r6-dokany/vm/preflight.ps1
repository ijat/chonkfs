<#
 M4 VM preflight (plan D12), run at the start of every VM session of steps 0 to 8 and logged:
   powershell -NoProfile -ExecutionPolicy Bypass -File preflight.ps1 -Letters X,Y,Z,M [-Build] [-Exclusive] [-NoDokan]
 Checks, in order: free C:, the session's drive letters, foreign mount/test processes (kind i), other builds
 (kind ii), a 10 s CPU sample, pending restart, WinFsp driver and launcher, the toolchain (a real build of
 tcprobe), and with -NoDokan that nothing of Dokan is installed (step 0 only).
   -Build      free C: must be >= 22 GB (a build follows), else >= 20 GB
   -Exclusive  steps 0, 1, 6, 7: other builds and CPU contention fail the preflight; otherwise they are recorded
 Prints one `CHECK <name> PASS|FAIL|NOTE <detail>` line per check and ends with `PREFLIGHT PASS` (exit 0) or
 `PREFLIGHT FAIL <names>` (exit 1). It never stops, kills or changes anything it finds.
 Processes are told apart by image name and path, never by owner: the other project on this VM runs under the
 same account (its trees under C:\Users\claude\lp).
#>
param(
    [Parameter(Mandatory)][string[]]$Letters,
    [switch]$Build,
    [switch]$Exclusive,
    [switch]$NoDokan
)
$ErrorActionPreference = 'Continue'
$R5 = Join-Path $env:USERPROFILE 'r5'
$R6 = Join-Path $env:USERPROFILE 'r6'
# -File passes `X,Y,Z,M` as one string; split it so both call forms work.
$Letters = @($Letters | ForEach-Object { $_ -split ',' } | Where-Object { $_ -ne '' })
$failed = New-Object System.Collections.Generic.List[string]
function Check([string]$Name, [string]$Verdict, [string]$Detail) {
    Write-Host "CHECK $Name $Verdict $Detail"
    if ($Verdict -eq 'FAIL') { $failed.Add($Name) }
}
function Under-Ours([string]$s) {
    if (-not $s) { return $false }
    $l = $s.ToLowerInvariant()
    return $l.Contains($R5.ToLowerInvariant()) -or $l.Contains($R6.ToLowerInvariant())
}

Write-Host "=== preflight at $([DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')) letters=$($Letters -join ',') build=$Build exclusive=$Exclusive nodokan=$NoDokan"

# ---- disk
$free = [math]::Round((Get-PSDrive C).Free / 1GB, 2)
$need = if ($Build) { 22 } else { 20 }
Check 'disk' $(if ($free -ge $need) { 'PASS' } else { 'FAIL' }) "free C: $free GB (need >= $need)"

# ---- drive letters: neither a drive of this session nor a global mount point
$mv = (& mountvol.exe 2>&1) -join "`n"
foreach ($raw in $Letters) {
    $L = $raw.TrimEnd(':', '\').ToUpperInvariant()
    $ps = Get-PSDrive -PSProvider FileSystem -Name $L -ErrorAction SilentlyContinue
    $inMv = $mv -match "(?m)^\s+$L`:\\\s*$"
    Check "letter-$L" $(if (-not $ps -and -not $inMv) { 'PASS' } else { 'FAIL' }) "psdrive=$([bool]$ps) mountvol=$inMv"
}

# ---- processes
$procs = @(Get-CimInstance Win32_Process)
$kindI = @($procs | Where-Object { $_.Name -match '^(serve|memfs|mirror|fsx|winfsp-tests|launchctl|dokanctl)' -and $_.ProcessId -ne $PID })
Check 'proc-mount-test' $(if ($kindI.Count -eq 0) { 'PASS' } else { 'FAIL' }) $(if ($kindI.Count -eq 0) { 'none' } else { ($kindI | ForEach-Object { "$($_.Name)#$($_.ProcessId) path=$($_.ExecutablePath)" }) -join '; ' })
$kindII = @($procs | Where-Object { $_.Name -match '^(cargo|rustc|link|cl)\.exe$' -and -not (Under-Ours $_.ExecutablePath) -and -not (Under-Ours $_.CommandLine) })
$detail = if ($kindII.Count -eq 0) { 'none' } else { ($kindII | ForEach-Object { "$($_.Name)#$($_.ProcessId) cmd=$(([string]$_.CommandLine).Substring(0, [math]::Min(160, ([string]$_.CommandLine).Length)))" }) -join '; ' }
Check 'proc-build' $(if ($kindII.Count -eq 0) { 'PASS' } elseif ($Exclusive) { 'FAIL' } else { 'NOTE' }) $detail

# ---- 10 s CPU sample (lesson 2026-10-15): a non-system process above ~20 % of the machine is reported
$cores = [Environment]::ProcessorCount
$t0 = @{}; Get-Process | ForEach-Object { try { $t0[$_.Id] = $_.TotalProcessorTime.TotalSeconds } catch {} }
Start-Sleep -Seconds 10
$hot = @()
foreach ($p in Get-Process) {
    if (-not $t0.ContainsKey($p.Id) -or $p.Id -eq 0) { continue }
    try { $d = $p.TotalProcessorTime.TotalSeconds - $t0[$p.Id] } catch { continue }
    $pct = [math]::Round(100 * $d / (10 * $cores), 1)
    if ($pct -ge 20) {
        $path = ($procs | Where-Object { $_.ProcessId -eq $p.Id } | Select-Object -First 1).ExecutablePath
        $system = (-not $path) -or $path.StartsWith($env:windir, 'OrdinalIgnoreCase') -or ($path -match 'Windows Defender')
        $hot += [pscustomobject]@{ N = $p.ProcessName; Id = $p.Id; Pct = $pct; System = $system }
    }
}
$foreignHot = @($hot | Where-Object { -not $_.System })
$detail = "cores=$cores; >=20 %: $(if ($hot.Count) { ($hot | ForEach-Object { "$($_.N)#$($_.Id)=$($_.Pct)%$(if ($_.System) { '(system)' })" }) -join ', ' } else { 'none' })"
Check 'cpu' $(if ($foreignHot.Count -eq 0) { 'PASS' } elseif ($Exclusive) { 'FAIL' } else { 'NOTE' }) $detail

# ---- pending restart
$pend = @()
if (Test-Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending') { $pend += 'CBS-RebootPending' }
if (Test-Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired') { $pend += 'WU-RebootRequired' }
$pfro = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager' -Name PendingFileRenameOperations -ErrorAction SilentlyContinue).PendingFileRenameOperations
if ($pfro) { $pend += "PendingFileRenameOperations($(@($pfro | Where-Object { $_ }).Count) entries: $((@($pfro | Where-Object { $_ }) | Select-Object -First 4) -join ' | '))" }
Check 'restart' $(if ($pend.Count -eq 0) { 'PASS' } else { 'FAIL' }) $(if ($pend.Count) { $pend -join '; ' } else { 'none pending' })

# ---- WinFsp
$drv = @(Get-CimInstance Win32_SystemDriver | Where-Object { $_.Name -like 'WinFsp*' })
$svc = Get-Service -Name 'WinFsp.Launcher' -ErrorAction SilentlyContinue
$ok = ($drv.Count -ge 1) -and (@($drv | Where-Object { $_.State -ne 'Running' }).Count -eq 0) -and $svc -and ($svc.Status -eq 'Running')
Check 'winfsp' $(if ($ok) { 'PASS' } else { 'FAIL' }) "drivers=$(($drv | ForEach-Object { $_.Name + ':' + $_.State }) -join ',') launcher=$(if ($svc) { $svc.Status } else { 'absent' })"

# ---- Dokan (step 0 only: nothing of it may be on the VM)
if ($NoDokan) {
    $un = @(foreach ($k in 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*') {
        Get-ItemProperty $k -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName -like 'Dokan*' } | ForEach-Object { $_.DisplayName } })
    $dll = Test-Path (Join-Path $env:windir 'System32\dokan2.dll')
    $ddrv = @(Get-CimInstance Win32_SystemDriver | Where-Object { $_.Name -like 'dokan*' } | ForEach-Object { $_.Name })
    Check 'no-dokan' $(if ($un.Count -eq 0 -and -not $dll -and $ddrv.Count -eq 0) { 'PASS' } else { 'FAIL' }) "uninstall=$($un -join ',') dokan2.dll=$dll drivers=$($ddrv -join ',')"
}

# ---- toolchain, as a build (P9)
$rv = (& rustc -V 2>&1) -join ' '
Check 'rustc' $(if ($rv -match '^rustc 1\.92\.') { 'PASS' } else { 'FAIL' }) $rv
$tar = Get-Command tar.exe -ErrorAction SilentlyContinue
Check 'tar' $(if ($tar) { 'PASS' } else { 'FAIL' }) $(if ($tar) { $tar.Source } else { 'not found' })
$tc = Join-Path $PSScriptRoot 'tcprobe'
$tgt = Join-Path $R6 'tcprobe-target'
New-Item -ItemType Directory -Force $R6 | Out-Null
$cached = Test-Path (Join-Path $tgt 'release\tcprobe.exe')
$cargoArgs = @('build', '--release', '--locked', '--manifest-path', (Join-Path $tc 'Cargo.toml'), '--target-dir', $tgt)
if ($cached) { $cargoArgs += '--offline' }
$blog = Join-Path $R6 'tcprobe-build.log'
& cargo @cargoArgs *> $blog
$bcode = $LASTEXITCODE
$exe = Join-Path $tgt 'release\tcprobe.exe'
$mark = if ($bcode -eq 0 -and (Test-Path $exe)) { (& $exe 2>&1) -join ' ' } else { '' }
Check 'toolchain' $(if ($bcode -eq 0 -and $mark -eq 'TCPROBE OK 4242') { 'PASS' } else { 'FAIL' }) "cargo build exit=$bcode offline=$cached marker='$mark' log=$blog"
if ($bcode -ne 0) { Get-Content $blog -Tail 8 | ForEach-Object { Write-Host "  ! $_" } }

if ($failed.Count -eq 0) { Write-Host 'PREFLIGHT PASS'; exit 0 }
Write-Host "PREFLIGHT FAIL $($failed -join ',')"
exit 1
