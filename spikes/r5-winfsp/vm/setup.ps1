<#
 r5 step 0: Windows VM preparation and WinFsp 2.2 install. One phase per run:

   powershell -NoProfile -ExecutionPolicy Bypass -File setup.ps1 -Phase a|b|c|d|e|f|g|h|i|end

 Root dir: $env:USERPROFILE\r5 (dl, tools, logs). Every command that touches a
 mount goes through bounded.ps1 (D7 W3). memfs is only ever stopped through
 launchctl-x64 (D7 W1). Prints raw results; the README rows quote them.
#>
param([Parameter(Mandatory)][string]$Phase)
$ErrorActionPreference = 'Continue'
$R5      = Join-Path $env:USERPROFILE 'r5'
$DL      = Join-Path $R5 'dl'
$TOOLS   = Join-Path $R5 'tools'
$LOGS    = Join-Path $R5 'logs'
$BOUNDED = Join-Path $PSScriptRoot 'bounded.ps1'
$VER     = '2.2.26323'
$MSI_URL = "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-$VER.msi"
$ZIP_URL = "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-tests-$VER.zip"
$MSI_SHA = '36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19'
$ZIP_SHA = '17bdae984b2683f9a6e37d3b2d394c7fbd71cb9295c4b450370641648a8a0276'
$SECFS   = '6ac65cda46abc2be39c7b137debf9521052edbaf'
New-Item -ItemType Directory -Force $LOGS | Out-Null

function InstallDir {
    (Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\WinFsp' -ErrorAction SilentlyContinue).InstallDir
}
# Run a command through bounded.ps1; echo its verdict line and the captured output.
function Bounded([int]$Sec, [string]$Out, [string]$Exe, [string]$ArgStr = '', [string]$Cwd = $R5) {
    $v = & $BOUNDED -TimeoutSec $Sec -Out $Out -Cmd $Exe -ArgList $ArgStr -WorkDir $Cwd
    "bounded($Sec s) $Exe $ArgStr => $v"
    if (Test-Path $Out) { Get-Content $Out -Tail 60 }
    if ((Test-Path "$Out.err") -and (Get-Item "$Out.err").Length -gt 0) { '--stderr--'; Get-Content "$Out.err" -Tail 20 }
    return
}

# launchctl-x64 with an empty-string argument kept (PowerShell drops '' in a native call).
# Disk mount, as WinFsp's own CI starts memfs: `start memfs64 <inst> "" M:`; pass
# '\memfs64\<inst>' as $Prefix for a network (UNC-prefix) mount instead.
function LctStart([string]$Inst, [string]$Prefix, [string]$Drive) {
    $lct = Join-Path (InstallDir) 'bin\launchctl-x64.exe'
    $a = "start memfs64 $Inst `"$Prefix`" $Drive"
    $p = Start-Process $lct -ArgumentList $a -Wait -PassThru -NoNewWindow
    "launchctl-x64 $a => exit $($p.ExitCode)"
}

switch ($Phase) {
'a' {
    $free = (Get-PSDrive C).Free
    "free C: $([math]::Round($free/1GB,1)) GB (need >= 20)"
    if ($free -lt 20GB) { 'STOP: not enough disk'; exit 1 }
    rustc -V
    rustup show active-toolchain
    "Windows $((Get-CimInstance Win32_OperatingSystem).Version) $((Get-CimInstance Win32_OperatingSystem).Caption)"
    $vw = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    & $vw -latest -products * -find 'VC\Tools\MSVC\**\bin\Hostx64\x64\cl.exe'
    & $vw -latest -products * -property installationPath
}
'b' {
    if (Test-Path $DL) { 'STOP: dl exists already'; exit 1 }
    New-Item -ItemType Directory $DL | Out-Null
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -UseBasicParsing -Uri $MSI_URL -OutFile (Join-Path $DL "winfsp-$VER.msi")
    Invoke-WebRequest -UseBasicParsing -Uri $ZIP_URL -OutFile (Join-Path $DL "winfsp-tests-$VER.zip")
    $ok = $true
    foreach ($pair in @(@("winfsp-$VER.msi", $MSI_SHA), @("winfsp-tests-$VER.zip", $ZIP_SHA))) {
        $f = Join-Path $DL $pair[0]
        $h = (Get-FileHash -Algorithm SHA256 $f).Hash.ToLower()
        "$($pair[0]) $((Get-Item $f).Length) B sha256=$h expected=$($pair[1]) match=$($h -eq $pair[1])"
        if ($h -ne $pair[1]) { $ok = $false }
    }
    if (-not $ok) { Remove-Item -Recurse -Force $DL; 'STOP: hash mismatch, dl removed'; exit 1 }
    $sig = Get-AuthenticodeSignature (Join-Path $DL "winfsp-$VER.msi")
    "Authenticode status=$($sig.Status) signer=$($sig.SignerCertificate.Subject)"
}
'c' {
    # The hash was checked in phase b; re-check right before installing.
    $f = Join-Path $DL "winfsp-$VER.msi"
    if ((Get-FileHash -Algorithm SHA256 $f).Hash.ToLower() -ne $MSI_SHA) { 'STOP: hash mismatch'; exit 1 }
    $log = Join-Path $R5 'winfsp-install.log'
    $p = Start-Process msiexec.exe -ArgumentList "/i `"$f`" /qn /norestart ADDLOCAL=F.Main,F.User,F.Developer /l*v `"$log`"" -Wait -PassThru
    "msiexec exit code: $($p.ExitCode)"
    if ($p.ExitCode -ne 0) { Get-Content $log -Tail 30 }
}
'd' {
    $dir = InstallDir
    "InstallDir (HKLM SOFTWARE\WOW6432Node\WinFsp) = $dir"
    foreach ($rel in 'inc\winfsp\winfsp.h','lib\winfsp-x64.lib','bin\winfsp-x64.dll','bin\memfs-x64.exe','bin\launchctl-x64.exe') {
        "$rel exists=$(Test-Path (Join-Path $dir $rel))"
    }
    sc.exe query WinFsp.Launcher
    sc.exe query WinFsp
    Get-Service | Where-Object { $_.Name -like '*WinFsp*' } | Format-Table Name, DisplayName, Status, StartType -AutoSize | Out-String
    # Product code from the uninstall key (no Win32_Product: it triggers MSI self-repair of every product).
    Get-ChildItem 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall','HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall' |
        Get-ItemProperty | Where-Object { $_.DisplayName -like 'WinFsp*' } |
        ForEach-Object { "uninstall key: $($_.PSChildName) DisplayName=$($_.DisplayName) DisplayVersion=$($_.DisplayVersion) UninstallString=$($_.UninstallString)" }
    Get-Item (Join-Path $dir 'bin\winfsp-x64.dll') | ForEach-Object { "dll version=$($_.VersionInfo.FileVersion)" }
}

'e' {
    $LCT = Join-Path (InstallDir) 'bin\launchctl-x64.exe'
    $IO  = Join-Path $PSScriptRoot 'mountio.ps1'
    $TP  = Join-Path $PSScriptRoot 'testpath.ps1'
    "M: before start, Test-Path (bounded):"
    Bounded 10 (Join-Path $LOGS 'e-pre.txt') 'powershell.exe' "-NoProfile -ExecutionPolicy Bypass -File `"$TP`" -Drive M:"
    "--- start memfs64 r5ctl"
    LctStart 'r5ctl' '' 'M:'
    Start-Sleep 2
    "--- dir M:\ (bounded 10 s)"
    Bounded 10 (Join-Path $LOGS 'e-dir.txt') 'cmd.exe' '/c dir M:\'
    "--- 1 MiB write/read/compare (bounded 30 s)"
    Bounded 30 (Join-Path $LOGS 'e-io.txt') 'powershell.exe' "-NoProfile -ExecutionPolicy Bypass -File `"$IO`" -Drive M:"
    "--- info / list"
    & $LCT info memfs64 r5ctl
    & $LCT list
    "--- stop memfs64 r5ctl"
    & $LCT stop memfs64 r5ctl
    "launchctl stop exit=$LASTEXITCODE"
    $t = Get-Date
    do {
        Bounded 5 (Join-Path $LOGS 'e-post.txt') 'powershell.exe' "-NoProfile -ExecutionPolicy Bypass -File `"$TP`" -Drive M:" | Out-Null
        $gone = (Get-Content (Join-Path $LOGS 'e-post.txt') -ErrorAction SilentlyContinue) -match 'False'
        if (-not $gone) { Start-Sleep -Milliseconds 500 }
    } until ($gone -or ((Get-Date) - $t).TotalSeconds -gt 10)
    "Test-Path M:\ false after $([math]::Round(((Get-Date) - $t).TotalSeconds,1)) s: $gone"
    "launchctl list after stop:"
    & $LCT list
}
'f' {
    # winfsp-tests default set on a fresh launcher memfs (known-good control).
    $LCT = Join-Path (InstallDir) 'bin\launchctl-x64.exe'
    $TP  = Join-Path $PSScriptRoot 'testpath.ps1'
    $exe = Join-Path $TOOLS 'winfsp-tests\winfsp-tests-x64.exe'
    $out = Join-Path $LOGS 'f-winfsp-tests-memfs.txt'
    LctStart 'r5ctl' '' 'M:'
    Start-Sleep 2
    # winfsp-tests imports winfsp-x64.dll statically: this process's PATH (not the system's) finds it.
    $env:PATH = (Join-Path (InstallDir) 'bin') + ';' + $env:PATH
    $t = Get-Date
    $v = & $BOUNDED -TimeoutSec 600 -Out $out -Cmd $exe -ArgList '--external --resilient' -WorkDir 'M:\'
    "winfsp-tests-x64 --external --resilient (cwd M:\, 600 s bound) => $v after $([int]((Get-Date)-$t).TotalSeconds) s"
    if ($v -like 'STUCK*') { 'STOP: stuck, memfs left running, not killed (D7)'; exit 4 }
    $lines = Get-Content $out
    "output lines: $($lines.Count); OK lines: $(($lines | Select-String ' OK ').Count)"
    "non-OK lines:"; $lines | Where-Object { $_ -notmatch ' OK [0-9.]+s$' } | Select-Object -First 60
    & $LCT stop memfs64 r5ctl
    Bounded 5 (Join-Path $LOGS 'f-post.txt') 'powershell.exe' "-NoProfile -ExecutionPolicy Bypass -File `"$TP`" -Drive M:"
}
'g' {
    # Build fsx.exe from secfs.test at the pinned commit (WinFsp's own CI stand-in).
    $src = Join-Path $TOOLS 'secfs.test'
    if (-not (Test-Path $src)) { git clone https://github.com/billziss-gh/secfs.test $src 2>&1 | Out-String }
    git -C $src checkout $SECFS 2>&1 | Out-String
    "HEAD = $(git -C $src rev-parse HEAD)"
    $vw = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vcvars = Join-Path (& $vw -latest -products * -property installationPath) 'VC\Auxiliary\Build\vcvars64.bat'
    $dir = Join-Path $src 'fstools\src\fsx'
    $bat = Join-Path $LOGS 'g-build.bat'
    "@echo off`r`ncall `"$vcvars`" >nul`r`ncd /d `"$dir`"`r`ncl /MT /W2 fsx.c win\*.c ntdll.lib /link /subsystem:console`r`necho CL_EXIT=%ERRORLEVEL%" | Set-Content -Encoding ASCII $bat
    cmd /c "`"$bat`" 2>&1" | Select-Object -Last 25
    "fsx.exe exists=$(Test-Path (Join-Path $dir 'fsx.exe'))"
    "--- usage"
    cmd /c "`"$(Join-Path $dir 'fsx.exe')`" 2>&1" | Select-Object -First 30
}
'h' {
    $root = Join-Path $TOOLS 'fsx-rs'
    cargo install fsx --version '=0.3.2' --locked --root $root 2>&1 | ForEach-Object { "$_" } | Select-Object -Last 30
    "cargo install exit=$LASTEXITCODE"
}
'i' {
    foreach ($k in 'HKLM:\SOFTWARE\Python\PythonCore\2.7','HKCU:\SOFTWARE\Python\PythonCore\2.7','HKLM:\SOFTWARE\WOW6432Node\Python\PythonCore\2.7') {
        "$k registered=$(Test-Path $k)"
    }
    Get-ChildItem 'HKLM:\SOFTWARE\Python\PythonCore','HKCU:\SOFTWARE\Python\PythonCore' -ErrorAction SilentlyContinue | ForEach-Object { "registered: $($_.Name)" }
}
'g2' {
    # fsx.exe -N 5000 test xxxxxx: on an NTFS scratch dir (control), then on the memfs control.
    $LCT = Join-Path (InstallDir) 'bin\launchctl-x64.exe'
    $TP  = Join-Path $PSScriptRoot 'testpath.ps1'
    $fsx = Join-Path $TOOLS 'secfs.test\fstools\src\fsx\fsx.exe'
    $nt  = Join-Path $R5 'scratch\fsx-ntfs'
    if (Test-Path $nt) { 'STOP: scratch exists'; exit 1 }
    New-Item -ItemType Directory -Force $nt | Out-Null
    "--- NTFS"
    Bounded 300 (Join-Path $LOGS 'g2-ntfs.txt') $fsx '-N 5000 test xxxxxx' $nt
    "--- memfs"
    LctStart 'r5ctl' '' 'M:'
    Start-Sleep 2
    Bounded 300 (Join-Path $LOGS 'g2-memfs.txt') $fsx '-N 5000 test xxxxxx' 'M:\'
    & $LCT stop memfs64 r5ctl
    Bounded 5 (Join-Path $LOGS 'g2-post.txt') 'powershell.exe' "-NoProfile -ExecutionPolicy Bypass -File `"$TP`" -Drive M:"
    Remove-Item -Recurse -Force $nt
    "scratch removed: $(-not (Test-Path $nt))"
}
'end' {
    $LCT = Join-Path (InstallDir) 'bin\launchctl-x64.exe'
    $TP  = Join-Path $PSScriptRoot 'testpath.ps1'
    Bounded 5 (Join-Path $LOGS 'end-post.txt') 'powershell.exe' "-NoProfile -ExecutionPolicy Bypass -File `"$TP`" -Drive M:"
    "launchctl-x64 list:"; & $LCT list
    Get-CimInstance Win32_SystemDriver | Where-Object { $_.Name -like 'WinFsp*' } | ForEach-Object { "driver $($_.Name) State=$($_.State)" }
    (Get-Process -Name 'memfs-x64','winfsp-tests-x64','fsx' -ErrorAction SilentlyContinue | Measure-Object).Count
}
default { "unknown phase $Phase"; exit 2 }
}
