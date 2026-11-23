<#
 r5 step 2 functional probes, one per run:
   powershell -NoProfile -ExecutionPolicy Bypass -File probes.ps1 -Probe <name> [-Arg <x>]
 Prints raw output (the README rows quote it). Probe names: m1 m2hold m2peek m3 e1hold e1stop e1ctrl
 e2 n1 n2 s1 d1 f1 x1 p1 (see the README table).
#>
param([Parameter(Mandatory)][string]$Probe, [string]$Arg = '')
if ($Arg -eq 'trace') { $env:R5_TRACE_ON = '1' }
. (Join-Path $PSScriptRoot 'lib.ps1')

try {
switch ($Probe) {

'm1' {
    # Drive-letter mount from this SSH session: dir, write/read/hash, then a clean stop.
    if (Start-Serve 'm1' 'plain.chonk' 'X:' $(if ($Arg -eq 'trace') { '--trace' })) {
        Bnd 'm1-dir' 10 'cmd.exe' '/c dir X:\' | Out-Null
        BndPs 'm1-io' 60 'mountio.ps1' '-Drive X:' | Out-Null
        Bnd 'm1-echo' 10 'cmd.exe' '/c "echo hello> X:\a.txt & type X:\a.txt & dir X:\"' | Out-Null
        Start-Sleep -Seconds $(if ($Arg -match '^wait(\d+)$') { [int]$Matches[1] } else { 0 })   # lets the cache manager close lazily
    }
    Stop-Serve 'm1'
    Wait-Gone 'X:' | Out-Null
    Show-Err 'm1' $(if ($Arg -eq 'trace') { 60 } else { 15 })
}

'm3' {
    # Directory mount point: who creates it, who removes it; the global \\.\X: form; a letter picked by WinFsp.
    $mnt = Join-Path $R5 'mnt'
    New-Item -ItemType Directory -Force $mnt | Out-Null
    foreach ($case in 'absent', 'empty-dir', 'non-empty-dir') {
        $d = Join-Path $mnt 'd'
        Remove-Item -Recurse -Force $d -ErrorAction SilentlyContinue
        if ($case -ne 'absent') { New-Item -ItemType Directory $d | Out-Null }
        if ($case -eq 'non-empty-dir') { Set-Content (Join-Path $d 'inside.txt') 'x' }
        Say "=== mount point $d, state before: $case; exists=$(Test-Path $d)"
        if (Start-Serve "m3-$case" 'plain.chonk' $d) {
            Bnd "m3-$case-dir" 10 'cmd.exe' "/c dir `"$d`"" | Out-Null
            BndPs "m3-$case-io" 60 'mountio.ps1' "-Drive $d" | Out-Null
            Bnd "m3-$case-attr" 10 'cmd.exe' "/c dir /al `"$mnt`"" | Out-Null
        }
        Stop-Serve "m3-$case"
        Say "after stop: mount point exists=$(Test-Path $d); entries=$((Get-ChildItem $mnt -Force -ErrorAction SilentlyContinue | ForEach-Object Name) -join ',')"
        Show-Err "m3-$case" 4
    }
    Remove-Item -Recurse -Force (Join-Path $mnt 'd') -ErrorAction SilentlyContinue
    Say '=== global form \\.\X:'
    if (Start-Serve 'm3-global' 'plain.chonk' '\\.\X:') {
        Bnd 'm3-global-dir' 10 'cmd.exe' '/c dir X:\' | Out-Null
    }
    Stop-Serve 'm3-global'; Wait-Gone 'X:' | Out-Null
    Say '=== first free letter (*)'
    if (Start-Serve 'm3-star' 'plain.chonk' '*') {
        $mp = (@((Get-Content (Join-Path $RUN 'm3-star.out')) -match '^READY')[0] -replace '.*mount=(\S+).*', '$1')
        Bnd 'm3-star-dir' 10 'cmd.exe' "/c dir $mp\" | Out-Null
    }
    Stop-Serve 'm3-star'
}

'm2hold' {
    # Session A of M2: holds a drive-letter mount and a directory mount until session B is done.
    Remove-Item (Join-Path $RUN 'm2.release') -ErrorAction SilentlyContinue
    $d = Join-Path $R5 'mnt\d2'
    New-Item -ItemType Directory -Force (Join-Path $R5 'mnt') | Out-Null
    Remove-Item -Recurse -Force $d -ErrorAction SilentlyContinue
    Start-Serve 'm2a' 'plain.chonk' 'X:' | Out-Null
    Start-Serve 'm2b' 'plain.chonk' $d | Out-Null
    Say "HOLDING (session id $((Get-Process -Id $PID).SessionId)); waiting for $RUN\m2.release"
    $t = Get-Date
    while (-not (Test-Path (Join-Path $RUN 'm2.release')) -and ((Get-Date) - $t).TotalSeconds -lt 150) { Start-Sleep -Milliseconds 200 }
    Stop-Serve 'm2a'; Stop-Serve 'm2b'
    Wait-Gone 'X:' | Out-Null; Wait-Gone $d | Out-Null
    Say "directory mount point exists after stop: $(Test-Path $d)"
}
'm2peek' {
    # Session B of M2: what this other SSH logon session sees of A's mounts.
    $d = Join-Path $R5 'mnt\d2'
    Say "this session id: $((Get-Process -Id $PID).SessionId); quser:"
    cmd /c "quser 2>&1" | ForEach-Object { Say "  | $_" }
    foreach ($m in 'X:', $d) {
        Say "=== from session B: $m"
        BndPs 'm2-tp' 10 'testpath.ps1' "-Drive $m" | Out-Null
        Bnd 'm2-dir' 10 'cmd.exe' "/c dir `"$m\`"" | Out-Null
        BndPs 'm2-io' 60 'mountio.ps1' "-Drive $m" | Out-Null
    }
    Say '=== interactive desktop session: none logged on (quser above), so no schtasks /it probe'
    New-Item -ItemType File -Force (Join-Path $RUN 'm2.release') | Out-Null
    Say 'released session A'
}
'e1hold' {
    # Session A of E1: serve with the named stop event $Arg; ends when another session sets it.
    Remove-Item (Join-Path $RUN 'e1.release') -ErrorAction SilentlyContinue
    if (Start-Serve 'e1' 'plain.chonk' 'X:' "--stop-event $Arg") {
        Say "HOLDING with event $Arg (session id $((Get-Process -Id $PID).SessionId)); waiting for stop or $RUN\e1.release"
        $p = $script:live['e1'].Proc
        $t = Get-Date
        while (-not $p.HasExited -and -not (Test-Path (Join-Path $RUN 'e1.release')) -and ((Get-Date) - $t).TotalSeconds -lt 100) { Start-Sleep -Milliseconds 20 }
        if ($p.HasExited) { Say ("serve exited on its own, code {0}, {1:N2} s after HOLDING" -f $p.ExitCode, ((Get-Date) - $t).TotalSeconds) }
    }
    Stop-Serve 'e1'
    Wait-Gone 'X:' | Out-Null
    Show-Err 'e1' 4
}
'e1stop' {
    # Session B of E1: opens and sets the event $Arg; times how long the mount takes to go.
    $evt = $null
    try { $evt = [System.Threading.EventWaitHandle]::OpenExisting($Arg); Say "OpenExisting($Arg): ok" }
    catch { Say "OpenExisting($Arg): $($_.Exception.GetType().Name): $($_.Exception.Message.Split([char]10)[0].Trim())" }
    if ($evt) {
        $sw = [Diagnostics.Stopwatch]::StartNew()
        $evt.Set() | Out-Null
        Say 'event set'
        Wait-Gone 'X:' 10 | Out-Null
        Say ('elapsed from Set() to mount gone: {0:N0} ms' -f $sw.Elapsed.TotalMilliseconds)
    }
    New-Item -ItemType File -Force (Join-Path $RUN 'e1.release') | Out-Null
}
'e1ctrl' {
    # CTRL_BREAK to serve's process group in this console (see ctrlsend.c).
    $exe = Join-Path $RUN 'ctrlsend.exe'
    if (-not (Test-Path $exe)) {
        $vw = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
        $vcvars = Join-Path (& $vw -latest -products * -property installationPath) 'VC\Auxiliary\Build\vcvars64.bat'
        $bat = Join-Path $RUN 'build-ctrlsend.bat'
        "@echo off`r`ncall `"$vcvars`" >nul`r`ncd /d `"$RUN`"`r`ncl /nologo /W3 `"$PSScriptRoot\ctrlsend.c`" /Fe:ctrlsend.exe user32.lib" | Set-Content -Encoding ASCII $bat
        cmd /c "`"$bat`" 2>&1" | ForEach-Object { Say "  | $_" }
    }
    $e1img = Join-Path $RUN 'e1c.chonk'
    Copy-Item (Join-Path $IMG 'plain.chonk') $e1img -Force
    $out = Join-Path $RUN 'e1c.out'; $err = Join-Path $RUN 'e1c.err'
    Say "`$ ctrlsend $out $err `"serve $e1img X:`""
    $v = & $BOUNDED -TimeoutSec 60 -Out (Join-Path $RUN 'e1c-driver.txt') -Cmd $exe -ArgList "`"$out`" `"$err`" `"`"`"$SERVE`"`" `"`"$e1img`"`" X:`"" -WorkDir $RUN
    Say "  -> $v"
    Get-Content (Join-Path $RUN 'e1c-driver.txt') | ForEach-Object { Say "  | $_" }
    Get-Content $out | ForEach-Object { Say "  serve| $_" }
    Wait-Gone 'X:' | Out-Null
    Show-Err 'e1c' 4
}
'e2' {
    # Ending a mount while another process holds an open file on it.
    $go = Join-Path $RUN 'e2.go'
    Remove-Item $go -ErrorAction SilentlyContinue
    if (Start-Serve 'e2' 'plain.chonk' 'X:') {
        $hout = Join-Path $RUN 'e2-holder.txt'; $herr = Join-Path $RUN 'e2-holder.err'
        $h = Start-Process $PSF -ArgumentList "$PSARGS `"$(Join-Path $PSScriptRoot 'holder.ps1')`" -Path X:\hold.bin -Go `"$go`" -WaitSec 40" `
            -RedirectStandardOutput $hout -RedirectStandardError $herr -PassThru -WindowStyle Hidden
        $null = $h.Handle
        for ($i = 0; $i -lt 100 -and -not ((Get-Content $hout -ErrorAction SilentlyContinue) -match 'HOLDING'); $i++) { Start-Sleep -Milliseconds 200 }
        Get-Content $hout | ForEach-Object { Say "  holder| $_" }
        Say 'stopping serve while the holder has X:\hold.bin open'
        Stop-Serve 'e2'
        Wait-Gone 'X:' 10 | Out-Null
        New-Item -ItemType File -Force $go | Out-Null
        if ($h.WaitForExit(30000)) { Say "holder exited, code $($h.ExitCode)" } else { Say "STUCK $($h.Id): holder did not exit in 30 s; not killed (D7)" }
        Get-Content $hout | ForEach-Object { Say "  holder| $_" }
        Get-Content $herr -ErrorAction SilentlyContinue | Select-Object -First 5 | ForEach-Object { Say "  holder!| $_" }
        Bnd 'e2-after' 10 'cmd.exe' '/c dir X:\' | Out-Null
    }
    Show-Err 'e2' 4
}
'n1' {
    if (Start-Serve 'n1' 'names.chonk' 'X:') { BndPs 'n1-out' 120 'n1.ps1' '-Drive X:' | Out-Null
        Bnd 'n1-dir' 20 'cmd.exe' '/c "chcp 65001 >nul & dir /b X:\names"' | Out-Null }
    Stop-Serve 'n1'; Wait-Gone 'X:' | Out-Null; Show-Err 'n1' 30
}
'n2' {
    foreach ($mode in 'ci', 'cs') {
        $master = if ($mode -eq 'ci') { 'plain.chonk' } else { 'cs.chonk' }
        if (Start-Serve "n2$mode" $master 'X:') { BndPs "n2-$mode" 60 'n2.ps1' "-Drive X: -Mode $mode" | Out-Null }
        Stop-Serve "n2$mode"; Wait-Gone 'X:' | Out-Null; Show-Err "n2$mode" 8
    }
}
'x1' {
    if (Start-Serve 'x1' 'names.chonk' 'X:') { BndPs 'x1-out' 60 'x1.ps1' '-Drive X:' | Out-Null }
    Stop-Serve 'x1'; Wait-Gone 'X:' | Out-Null; Show-Err 'x1' 6
}
'f1' {
    if (Start-Serve 'f1' 'plain.chonk' 'X:') { BndPs 'f1-out' 60 'f1.ps1' "-Drive X: -Image `"$(Join-Path $RUN 'f1.chonk')`"" | Out-Null }
    Stop-Serve 'f1'; Wait-Gone 'X:' | Out-Null
    Say 'serve stderr flush lines:'; Get-Content (Join-Path $RUN 'f1.err') | Where-Object { $_ -match '^flush' } | ForEach-Object { Say "  ! $_" }
}
'p1' {
    Say "CPU snapshot before (top 5 by CPU time):"
    Get-Process | Sort-Object CPU -Descending | Select-Object -First 5 | ForEach-Object { Say ("  {0,-20} cpu={1:N1}s" -f $_.ProcessName, $_.CPU) }
    $nt = Join-Path $R5 'scratch\p1'
    New-Item -ItemType Directory -Force $nt | Out-Null
    BndPs 'p1-ntfs' 300 'p1.ps1' "-Dir `"$nt`"" | Out-Null
    if (Start-Serve 'p1' 'plain.chonk' 'X:') { BndPs 'p1-mount' 600 'p1.ps1' '-Dir X:\' | Out-Null }
    Stop-Serve 'p1'; Wait-Gone 'X:' | Out-Null; Show-Err 'p1' 4
    Remove-Item $nt -Recurse -Force
}

's1' {
    # Security: the fixed descriptor and what the usual tools do on top of it.
    $src = Join-Path $R5 'scratch\s1src'
    $dst = Join-Path $R5 'scratch\s1dst'
    Remove-Item $src, $dst -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force (Join-Path $src 'sub\deeper') | Out-Null
    Set-Content (Join-Path $src 'a.txt') 'alpha'; Set-Content (Join-Path $src 'sub\b.txt') 'bravo'; Set-Content (Join-Path $src 'sub\deeper\c.txt') 'charlie'
    $env:GIT_CONFIG_COUNT = '1'; $env:GIT_CONFIG_KEY_0 = 'safe.directory'; $env:GIT_CONFIG_VALUE_0 = '*'
    $env:GIT_CONFIG_GLOBAL = 'NUL'; $env:GIT_CONFIG_NOSYSTEM = '1'
    if (Start-Serve 's1' 'plain.chonk' 'X:') {
        Set-Content 'X:\f.txt' 'file'
        Bnd 's1-icacls-root' 20 'icacls.exe' 'X:\' | Out-Null
        Bnd 's1-icacls-file' 20 'icacls.exe' 'X:\f.txt' | Out-Null
        Bnd 's1-icacls-grant' 20 'icacls.exe' 'X:\f.txt /grant Everyone:F' | Out-Null
        Bnd 's1-icacls-after' 20 'icacls.exe' 'X:\f.txt' | Out-Null
        Bnd 's1-icacls-deny' 20 'icacls.exe' 'X:\f.txt /deny Everyone:R' | Out-Null
        Bnd 's1-icacls-after2' 20 'icacls.exe' 'X:\f.txt' | Out-Null
        Bnd 's1-readwrite-after-deny' 20 'cmd.exe' '/c "type X:\f.txt & echo more>> X:\f.txt & type X:\f.txt"' | Out-Null
        Bnd 's1-copyitem' 60 $PSF "-NoProfile -ExecutionPolicy Bypass -Command `"Copy-Item -Recurse '$src' X:\copy1; Get-ChildItem -Recurse X:\copy1 | ForEach-Object { `$_.FullName + ' ' + `$_.Length }`"" | Out-Null
        Bnd 's1-robocopy' 60 'robocopy.exe' "`"$src`" X:\copy2 /E /NP /NJH" | Out-Null
        Bnd 's1-robocopy-sec' 60 'robocopy.exe' "`"$src`" X:\copy3 /E /SEC /NP /NJH" | Out-Null
        Bnd 's1-cmdcopy' 20 'cmd.exe' "/c `"copy `"$src\a.txt`" X:\copied.txt`"" | Out-Null
        Bnd 's1-git-init' 60 'git.exe' 'init X:\repo' | Out-Null
        Set-Content 'X:\repo\r.txt' 'repo file'
        Bnd 's1-git-add' 60 'git.exe' '-C X:\repo add r.txt' | Out-Null
        Bnd 's1-git-commit' 60 'git.exe' '-C X:\repo -c user.name=r5 -c user.email=r5@example.invalid commit -m first' | Out-Null
        Bnd 's1-git-log' 60 'git.exe' '-C X:\repo log --oneline' | Out-Null
        Bnd 's1-git-fsck' 60 'git.exe' '-C X:\repo fsck' | Out-Null
    }
    Stop-Serve 's1'; Wait-Gone 'X:' | Out-Null; Show-Err 's1' 12
    Remove-Item $src, $dst -Recurse -Force -ErrorAction SilentlyContinue
}
'd1' {
    # D4: the DLL is loaded by full path; a planted winfsp-x64.dll beside the exe is not; a bad key fails closed.
    $inst = (Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\WinFsp').InstallDir
    $want = (Join-Path $inst 'bin\winfsp-x64.dll')
    Say "expected: $want"
    if (Start-Serve 'd1' 'plain.chonk' 'X:') {
        $ready = @((Get-Content (Join-Path $RUN 'd1.out')) -match '^READY')[0]
        $got = ($ready -replace '.*dll=(.*) dll_modules=.*', '$1')
        Say "GetModuleFileNameW of the loaded winfsp-x64.dll: $got"
        Say "equals InstallDir\bin\winfsp-x64.dll: $($got -ieq $want); modules named winfsp-x64.dll in the process: $(($ready -replace '.*dll_modules=', ''))"
    }
    Stop-Serve 'd1'; Wait-Gone 'X:' | Out-Null
    Say '=== fail closed: --regkey names a key that does not exist'
    Copy-Item (Join-Path $IMG 'plain.chonk') (Join-Path $RUN 'd1b.chonk') -Force
    Bnd 'd1-badkey' 20 $SERVE "`"$(Join-Path $RUN 'd1b.chonk')`" X: --regkey SOFTWARE\WOW6432Node\WinFsp-does-not-exist" | Out-Null
    Say '=== planted decoy: a stand-in winfsp-x64.dll beside a copy of serve.exe'
    $dir = Join-Path $RUN 'decoy'
    Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory $dir | Out-Null
    $bat = Join-Path $RUN 'build-decoy.bat'
    $vw = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vcvars = Join-Path (& $vw -latest -products * -property installationPath) 'VC\Auxiliary\Build\vcvars64.bat'
    "@echo off`r`ncall `"$vcvars`" >nul`r`ncd /d `"$dir`"`r`ncl /nologo /LD `"$PSScriptRoot\decoy.c`" /Fe:winfsp-x64.dll user32.lib" | Set-Content -Encoding ASCII $bat
    cmd /c "`"$bat`" 2>&1" | Select-Object -Last 3 | ForEach-Object { Say "  | $_" }
    Copy-Item $SERVE (Join-Path $dir 'serve.exe')
    $mark = Join-Path $RUN 'decoy-loaded.txt'
    Remove-Item $mark -ErrorAction SilentlyContinue
    $env:R5_DECOY_MARK = $mark
    $SERVE = Join-Path $dir 'serve.exe'
    if (Start-Serve 'd1c' 'plain.chonk' 'X:') {
        $ready = @((Get-Content (Join-Path $RUN 'd1c.out')) -match '^READY')[0]
        Say "decoy marker file written (decoy DllMain ran): $(Test-Path $mark)"
        Say ("loaded module: " + ($ready -replace '.*dll=(.*) dll_modules=.*', '$1'))
    }
    Stop-Serve 'd1c'; Wait-Gone 'X:' | Out-Null
}

default { Say "unknown probe $Probe" }
}
} finally { Stop-All }
