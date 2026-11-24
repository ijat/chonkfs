<#
 r6 step 1: Dokany 2.3.1 install beside WinFsp 2.2, and the controls. One phase per run:

   powershell -NoProfile -ExecutionPolicy Bypass -File setup.ps1 -Phase a|a2|b|c|d|e

   a   download Dokan_x64.msi into a new empty <R6>\dl; size, SHA-256, Authenticode
   a2  read the MSI's Feature and Condition tables (read-only database handle)
   b   size + hash again, msiexec INSTALLDEVFILES=1; product code and exit code recorded before the exit
       code is judged; then everything of c
   c   what is installed (re-runnable, changes nothing)
   d   WinFsp still works: r5's S0e (memfs mount, 1 MiB, stop, gone) and S0f (winfsp-tests whole set)
   e   Dokany memfs smoke: mount N:, dir, 1 MiB, dokanctl /u, memfs exits, N: gone (controls.ps1 -Smoke)

 Nothing here uninstalls, repairs or restarts anything; the uninstall command is printed, never run. Every
 command that touches a mount goes through bounded.ps1 (EXIT <code> | STUCK <pid>, no kill). WinFsp's memfs is
 stopped through launchctl only, Dokany's samples through dokanctl /u only. Each phase ends every mount it
 started (the SSH session's end would kill a server still running).
#>
param([Parameter(Mandatory)][string]$Phase)
$ErrorActionPreference = 'Continue'
. (Join-Path $PSScriptRoot '..\..\r5-winfsp\vm\lib.ps1')      # Say, Bnd, BndPs, Wait-Gone (r5's, unchanged)
$R6      = Join-Path $env:USERPROFILE 'r6'
$RUN     = Join-Path $R6 'run1'                                 # lib.ps1's helpers write their outputs here
$BOUNDED = Join-Path $PSScriptRoot 'bounded.ps1'
$DL      = Join-Path $R6 'dl'
$MSI     = Join-Path $DL 'Dokan_x64.msi'
$MSI_URL = 'https://github.com/dokan-dev/dokany/releases/download/v2.3.1.1000/Dokan_x64.msi'
$MSI_LEN = 9269248
$MSI_SHA = '69ff8cb37bfec3a75921c85ffd1c6370b50a9ec4ecef2cf3a009d488dcbf5465'
$WFBIN   = 'C:\Program Files (x86)\WinFsp\bin'
$WT      = Join-Path $R5 'tools\winfsp-tests\winfsp-tests-x64.exe'
New-Item -ItemType Directory -Force $RUN | Out-Null

# Size and hash of the MSI; prints one line, returns $true when both match.
function Check-Msi {
    if (-not (Test-Path $MSI)) { Say "MSI missing: $MSI"; return $false }
    $len = (Get-Item $MSI).Length
    $h = (Get-FileHash -Algorithm SHA256 $MSI).Hash.ToLower()
    Say "Dokan_x64.msi $len B (expected $MSI_LEN) sha256=$h expected=$MSI_SHA match=$(($len -eq $MSI_LEN) -and ($h -eq $MSI_SHA))"
    return ($len -eq $MSI_LEN) -and ($h -eq $MSI_SHA)
}

# Uninstall entries whose DisplayName starts with Dokan (never Win32_Product: it self-repairs every product).
function Dokan-Products {
    @(foreach ($k in 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*', 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*') {
        Get-ItemProperty $k -ErrorAction SilentlyContinue | Where-Object { $_.DisplayName -like 'Dokan*' }
    })
}

function Show-Products {
    $ps = Dokan-Products
    if ($ps.Count -eq 0) { Say 'product code: none found (no Uninstall entry with DisplayName Dokan*); uninstall command: no product registered'; return }
    foreach ($p in $ps) {
        Say "uninstall key: $($p.PSChildName) DisplayName=$($p.DisplayName) DisplayVersion=$($p.DisplayVersion) AppLocation=$($p.AppLocation) WindowsInstaller=$($p.WindowsInstaller)"
        Say "uninstall command (not run): msiexec /x $($p.PSChildName) /qn /norestart"
    }
}

# Pending-restart keys; prints them, returns the names that are set.
function Pending-Restart {
    $pend = @()
    if (Test-Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Component Based Servicing\RebootPending') { $pend += 'CBS-RebootPending' }
    if (Test-Path 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\WindowsUpdate\Auto Update\RebootRequired') { $pend += 'WU-RebootRequired' }
    $pfro = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager' -Name PendingFileRenameOperations -ErrorAction SilentlyContinue).PendingFileRenameOperations
    if ($pfro) { $pend += "PendingFileRenameOperations($((@($pfro | Where-Object { $_ }) | Select-Object -First 6) -join ' | '))" }
    $df = Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Services\Dokan2' -Name DeleteFlag -ErrorAction SilentlyContinue
    if ($df) { $pend += "Services\Dokan2\DeleteFlag=$($df.DeleteFlag)" }
    Say "pending restart: $(if ($pend.Count) { $pend -join '; ' } else { 'none (CBS RebootPending, WU RebootRequired, PendingFileRenameOperations, Services\Dokan2\DeleteFlag all absent)' })"
    return ,$pend
}

# Everything phase c records; returns the list of hard-stop reasons it found.
function Installed-Facts {
    $stop = @()
    Show-Products
    $app = (Dokan-Products | Select-Object -First 1).AppLocation
    $envLib = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment' -Name DokanLibrary2 -ErrorAction SilentlyContinue).DokanLibrary2
    Say "AppLocation=$app"
    Say "system variable DokanLibrary2=$envLib"
    if (-not $app) { $app = $envLib }
    $files = @()
    if ($app) { foreach ($rel in 'include\dokan\dokan.h', 'lib\dokan2.lib', 'sample\memfs\memfs.exe', 'sample\mirror\mirror.exe', 'dokanctl.exe') { $files += Join-Path $app $rel } }
    else { $stop += 'no install location (AppLocation and DokanLibrary2 both empty)' }
    $files += Join-Path $env:windir 'System32\dokan2.dll'
    $files += Join-Path $env:windir 'System32\drivers\dokan2.sys'
    foreach ($f in $files) {
        $e = Test-Path $f
        $v = if ($e) { (Get-Item $f).VersionInfo.FileVersion } else { '' }
        Say "file $f exists=$e$(if ($v) { " version=$v" })"
        if (-not $e) { $stop += "missing $f" }
    }
    $drv = @(Get-CimInstance Win32_SystemDriver | Where-Object { $_.Name -like 'dokan*' })
    if ($drv.Count -eq 0) { Say 'driver: no Win32_SystemDriver named dokan*'; $stop += 'no dokan driver service' }
    foreach ($d in $drv) { Say "driver $($d.Name) State=$($d.State) StartMode=$($d.StartMode) PathName=$($d.PathName)" }
    foreach ($f in (Join-Path $env:windir 'System32\drivers\dokan2.sys'), (Join-Path $env:windir 'System32\dokan2.dll')) {
        if (Test-Path $f) {
            $s = Get-AuthenticodeSignature $f
            Say "Authenticode $f status=$($s.Status) signer=$($s.SignerCertificate.Subject) issuer=$($s.SignerCertificate.Issuer)"
        }
    }
    $wf = @(Get-CimInstance Win32_SystemDriver | Where-Object { $_.Name -like 'WinFsp*' })
    foreach ($d in $wf) { Say "WinFsp driver $($d.Name) State=$($d.State)" }
    $pend = Pending-Restart
    if ($pend.Count) { $stop += "pending restart: $($pend -join '; ')" }
    return ,$stop
}

# launchctl-x64 start with the empty-string argument kept (r5 S0e: a disk mount, `start memfs64 <inst> "" M:`).
function Lct([string]$ArgStr) {
    $p = Start-Process (Join-Path $WFBIN 'launchctl-x64.exe') -ArgumentList $ArgStr -Wait -PassThru -NoNewWindow
    Say "launchctl-x64 $ArgStr => exit $($p.ExitCode)"
    return $p.ExitCode
}

switch ($Phase) {
'a' {
    if (Test-Path $DL) { Say "STOP: $DL exists already"; exit 1 }
    New-Item -ItemType Directory $DL | Out-Null
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -UseBasicParsing -Uri $MSI_URL -OutFile $MSI
    Say "downloaded $MSI_URL"
    $ok = Check-Msi
    $sig = Get-AuthenticodeSignature $MSI
    Say "Authenticode status=$($sig.Status) signer=$($sig.SignerCertificate.Subject) issuer=$($sig.SignerCertificate.Issuer) thumbprint=$($sig.SignerCertificate.Thumbprint)"
    if (-not $ok) { Say 'STOP: size or hash mismatch'; exit 1 }
    if ($sig.Status -ne 'Valid') { Say 'STOP: signature not Valid'; exit 1 }
    Say 'PHASE a PASS'
}
'a2' {
    # Read-only: OpenDatabase mode 0 = msiOpenDatabaseModeReadOnly.
    $inst = New-Object -ComObject WindowsInstaller.Installer
    $db = $inst.GetType().InvokeMember('OpenDatabase', 'InvokeMethod', $null, $inst, @($MSI, 0))
    function Rows([string]$Sql, [int]$Cols) {
        $view = $db.GetType().InvokeMember('OpenView', 'InvokeMethod', $null, $db, @($Sql))
        $view.GetType().InvokeMember('Execute', 'InvokeMethod', $null, $view, $null) | Out-Null
        $out = @()
        while ($true) {
            $rec = $view.GetType().InvokeMember('Fetch', 'InvokeMethod', $null, $view, $null)
            if ($null -eq $rec) { break }
            $out += ,@(1..$Cols | ForEach-Object { $rec.GetType().InvokeMember('StringData', 'GetProperty', $null, $rec, @($_)) })
        }
        $view.GetType().InvokeMember('Close', 'InvokeMethod', $null, $view, $null) | Out-Null
        [System.Runtime.InteropServices.Marshal]::ReleaseComObject($view) | Out-Null
        return ,$out
    }
    $feat = Rows 'SELECT `Feature`, `Feature_Parent`, `Level`, `Title` FROM `Feature`' 4
    Say "Feature table ($($feat.Count) rows): Feature | Feature_Parent | Level | Title"
    foreach ($r in $feat) { Say "  $($r -join ' | ')" }
    $cond = Rows 'SELECT `Feature_`, `Level`, `Condition` FROM `Condition`' 3
    Say "Condition table ($($cond.Count) rows): Feature_ | Level | Condition"
    foreach ($r in $cond) { Say "  $($r -join ' | ')" }
    [System.Runtime.InteropServices.Marshal]::ReleaseComObject($db) | Out-Null
    [System.Runtime.InteropServices.Marshal]::ReleaseComObject($inst) | Out-Null
    $ok = $true
    foreach ($f in 'DokanDevFeature', 'DokanLibBFeature') {
        $hit = @($cond | Where-Object { $_[0] -eq $f -and $_[1] -eq '1' -and ($_[2] -replace '\s', '') -match '^INSTALLDEVFILES=1$' })
        Say "$f exists=$([bool]($feat | Where-Object { $_[0] -eq $f })) condition Level 1 when INSTALLDEVFILES = 1: $($hit.Count -eq 1)"
        if ($hit.Count -ne 1) { $ok = $false }
    }
    if (-not $ok) { Say 'STOP: feature tables not as expected'; exit 1 }
    Say 'PHASE a2 PASS'
}
'b' {
    if (-not (Check-Msi)) { Say 'STOP: size or hash mismatch right before msiexec'; exit 1 }
    $log = Join-Path $R6 'dokan-install.log'
    if (Test-Path $log) { Say "STOP: $log exists (an install ran before?)"; exit 1 }
    if ((Dokan-Products).Count) { Say 'STOP: a Dokan product is registered already'; Show-Products; exit 1 }
    $t = Get-Date
    $p = Start-Process msiexec.exe -ArgumentList "/i `"$MSI`" /qn /norestart INSTALLDEVFILES=1 /l*v `"$log`"" -Wait -PassThru
    $code = $p.ExitCode
    # Recorded first, whatever the exit code: every later stop carries the undo command.
    Say ("msiexec /i `"$MSI`" /qn /norestart INSTALLDEVFILES=1 /l*v `"$log`" => exit code: $code after {0:N1} s" -f ((Get-Date) - $t).TotalSeconds)
    Show-Products
    if ($code -ne 0) { Say "STOP: msiexec exit $code (only 0 is accepted)"; Get-Content $log -Tail 40 | ForEach-Object { Say "  log| $_" } }
    Say "install log: $log ($((Get-Item $log -ErrorAction SilentlyContinue).Length) B); selected features:"
    Select-String -Path $log -Pattern 'Feature: ' -ErrorAction SilentlyContinue | Select-Object -First 20 | ForEach-Object { Say "  log| $($_.Line.Trim())" }
    $stop = Installed-Facts
    if ($code -ne 0) { $stop = @("msiexec exit $code") + $stop }
    if ($stop.Count) { Say "STOP: $($stop -join '; ')"; exit 1 }
    Say 'PHASE b PASS'
}
'c' {
    $stop = Installed-Facts
    if ($stop.Count) { Say "STOP: $($stop -join '; ')"; exit 1 }
    Say 'PHASE c PASS'
}
'd' {
    $IO = Join-Path $PSScriptRoot '..\..\r5-winfsp\vm\mountio.ps1'
    $pass = $true
    Say '--- S0e: launcher memfs on M:'
    if (-not (Wait-Gone 'M:' 1)) { Say 'STOP: M: is in use'; exit 1 }
    if ((Lct 'start memfs64 r6ctl "" M:') -ne 0) { Say 'STOP: memfs did not start'; exit 1 }
    Start-Sleep 2
    $v = Bnd 'd-dir' 10 'cmd.exe' '/c dir M:\'
    if ($v -like 'STUCK*') { Say 'STOP: STUCK on dir M:\ (memfs left running, not stopped)'; exit 4 }
    Get-CimInstance Win32_SystemDriver | Where-Object { $_.Name -like 'WinFsp*' } | ForEach-Object { Say "driver $($_.Name) State=$($_.State) (memfs mounted)"; if ($_.State -ne 'Running') { $pass = $false } }
    $v = Bnd 'd-io' 30 $PSF "$PSARGS `"$IO`" -Drive M:"
    if ($v -like 'STUCK*') { Say 'STOP: STUCK on the 1 MiB test'; exit 4 }
    if ($v -ne 'EXIT 0') { $pass = $false }
    Lct 'stop memfs64 r6ctl' | Out-Null
    if (-not (Wait-Gone 'M:')) { $pass = $false }
    Say '--- S0f: winfsp-tests whole set on a fresh launcher memfs on M:'
    if ((Lct 'start memfs64 r6ctl "" M:') -ne 0) { Say 'STOP: memfs did not start'; exit 1 }
    Start-Sleep 2
    $env:PATH = "$WFBIN;" + $env:PATH            # winfsp-tests imports winfsp-x64.dll statically
    $out = Join-Path $RUN 'd-winfsp-tests.txt'
    $t = Get-Date
    $v = & $BOUNDED -TimeoutSec 600 -Out $out -Cmd $WT -ArgList '--external --resilient' -WorkDir 'M:\'
    Say ("winfsp-tests-x64 --external --resilient (cwd M:\, 600 s bound) => $v after {0:N0} s" -f ((Get-Date) - $t).TotalSeconds)
    if ($v -like 'STUCK*') { Say 'STOP: STUCK in winfsp-tests (memfs left running, not stopped)'; exit 4 }
    $lines = @(Get-Content $out)
    $ok = @($lines | Where-Object { $_ -match ' OK \d+\.\d+s$' })
    $complete = [bool]($lines -match '^--- COMPLETE ---')
    Say "output lines: $($lines.Count); OK lines: $($ok.Count); COMPLETE=$complete"
    Say "non-OK lines:"; $lines | Where-Object { $_ -notmatch ' OK \d+\.\d+s$' } | Select-Object -First 40 | ForEach-Object { Say "  | $_" }
    $names = @($ok | ForEach-Object { if ($_ -match '^([a-z0-9_]+)') { $Matches[1] } })
    Say "PASS LIST winfsp-memfs ($($names.Count)): $($names -join ',')"
    if (-not ($v -eq 'EXIT 0' -and $complete -and $ok.Count -eq 78)) { $pass = $false }
    Lct 'stop memfs64 r6ctl' | Out-Null
    if (-not (Wait-Gone 'M:')) { $pass = $false }
    if (-not $pass) { Say 'STOP: WinFsp memfs control not as known (78/78, hash equal, gone)'; exit 1 }
    Say 'PHASE d PASS'
}
'e' {
    & $PSF -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'controls.ps1') -Target dokan-memfs -Smoke
    exit $LASTEXITCODE
}
default { "unknown phase $Phase"; exit 2 }
}
