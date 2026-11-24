<#
 r6 step 4 functional probes, one per run (r5's probes.ps1 on the shared r6 lib):
   powershell -NoProfile -ExecutionPolicy Bypass -File probes.ps1 -Layer dokany [-Mapping v2] -Probe <name> [-Arg <x>]
 Prints raw output (the README rows quote it). Probes: m1 (mount, I/O, clean stop), n1 (name zoo), n2 (case, ci and cs),
 s1 (security, copy tools, git), x1 (links, symlinks, xattrs), f1 (FlushFileBuffers -> commit), r1 (open handle at the stop:
 lookup/forget and leftover closes), u1 (volume removed from outside), d1 (K8: dokan2.dll from System32 only, decoy),
 vol (GetVolumeInformationW read-back at the cap). Step 5 (both layers): e1hold / e1stop (K5: serve on X: with the
 stop event -Arg, a second SSH connection sets it; -Arg ctl holds a serve for `dokanctl /u X` from `u2stop`), e2 (the
 holder at the stop, as r1), k7hold / k7peek (K7: -Arg letter|mm|session|dir-absent|dir-empty|dir-nonempty; peek from
 a second SSH connection, `-Arg <case>@<mount>` aims it at another mount point), k9 (listing and spelling cost on the
 layer's volume) and k9ntfs, p4 (C7 loop on the layer's volume). Run `preflight.ps1 -Letters X` first (D12).
#>
param(
    [ValidateSet('winfsp', 'dokany')][string]$Layer = 'dokany',
    [ValidateSet('v1', 'v2')][string]$Mapping = 'v2',
    [Parameter(Mandatory)][string]$Probe,
    [string]$Arg = ''
)
if ($Arg -eq 'trace') { $env:R5_TRACE_ON = '1' }
. (Join-Path $PSScriptRoot 'lib.ps1')
Use-Layer $Layer $Mapping
Say "=== probe $Probe layer=$Layer mapping=$Mapping at $([DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')); serve=$SERVE"

try {
switch ($Probe) {

'm1' {
    # Drive-letter mount from this SSH session: dir, write/read/hash, then a clean stop.
    if (Start-Serve 'm1' 'plain.chonk' 'X:' $(if ($Arg -eq 'trace') { '--trace' })) {
        Test-VolumeCap 'X:' '' | Out-Null
        Bnd 'm1-dir' 10 'cmd.exe' '/c dir X:\' | Out-Null
        BndPs 'm1-io' 60 'mountio.ps1' '-Drive X:' | Out-Null
        Bnd 'm1-echo' 10 'cmd.exe' '/c "echo hello> X:\a.txt & type X:\a.txt & dir X:\"' | Out-Null
        Start-Sleep -Seconds $(if ($Arg -match '^wait(\d+)$') { [int]$Matches[1] } else { 0 })   # lets the cache manager close lazily
    }
    Stop-Serve 'm1'
    Wait-Gone 'X:' | Out-Null
    Show-Err 'm1' $(if ($Arg -eq 'trace') { 60 } else { 15 })
}

'vol' {
    # The cap read back with GetVolumeInformationW, for the cap given in -Arg (a --name-cap value) or the mapping's default.
    $extra = if ($Arg -match '^\d+$') { "--name-cap $Arg" } else { '' }
    if (Start-Serve 'vol' 'plain.chonk' 'X:' $extra) {
        Test-VolumeCap 'X:' $extra | Out-Null
        Get-Content (Join-Path $RUN 'volinfo.txt') | ForEach-Object { Say "  volinfo| $_" }
    }
    Stop-Serve 'vol'; Wait-Gone 'X:' | Out-Null; Show-Err 'vol' 4
}

'n1' {
    if (Start-Serve 'n1' 'names.chonk' 'X:') {
        BndPs 'n1-out' 120 'n1.ps1' '-Drive X:' | Out-Null
        Bnd 'n1-dir' 20 'cmd.exe' '/c "chcp 65001 >nul & dir /b X:\names"' | Out-Null
    }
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

's1' {
    # Security: the fixed descriptor and what the usual tools do on top of it.
    $src = Join-Path $R6 'scratch\s1src'
    Remove-Item $src -Recurse -Force -ErrorAction SilentlyContinue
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
        Bnd 's1-git-commit' 60 'git.exe' '-C X:\repo -c user.name=r6 -c user.email=r6@example.invalid commit -m first' | Out-Null
        Bnd 's1-git-log' 60 'git.exe' '-C X:\repo log --oneline' | Out-Null
        Bnd 's1-git-fsck' 60 'git.exe' '-C X:\repo fsck' | Out-Null
    }
    Stop-Serve 's1'; Wait-Gone 'X:' | Out-Null; Show-Err 's1' 12
    Remove-Item $src -Recurse -Force -ErrorAction SilentlyContinue
}

{ $_ -in 'r1', 'e2' } {
    # Lookup references with a file still open at the stop (r5 E2/R1): what the holder sees, what the counters say.
    # `e2` is the same probe for step 5's K5 rows on either layer (own image and logs per layer).
    $nm = if ($Probe -eq 'e2') { "e2-$Layer" } else { 'r1' }
    $go = Join-Path $RUN "$nm.go"
    Remove-Item $go -ErrorAction SilentlyContinue
    if (Start-Serve $nm 'plain.chonk' 'X:') {
        $hout = Join-Path $RUN "$nm-holder.txt"; $herr = Join-Path $RUN "$nm-holder.err"
        $h = Start-Process $PSF -ArgumentList "$PSARGS `"$(Join-Path $PSScriptRoot 'holder.ps1')`" -Path X:\hold.bin -Go `"$go`" -WaitSec 40" `
            -RedirectStandardOutput $hout -RedirectStandardError $herr -PassThru -WindowStyle Hidden
        $null = $h.Handle
        for ($i = 0; $i -lt 100 -and -not ((Get-Content $hout -ErrorAction SilentlyContinue) -match 'HOLDING'); $i++) { Start-Sleep -Milliseconds 200 }
        Get-Content $hout | ForEach-Object { Say "  holder| $_" }
        Say 'stopping serve while the holder has X:\hold.bin open'
        Stop-Serve $nm
        Wait-Gone 'X:' 10 | Out-Null
        New-Item -ItemType File -Force $go | Out-Null
        if ($h.WaitForExit(30000)) { Say "holder exited, code $($h.ExitCode)" } else { Say "STUCK $($h.Id): holder did not exit in 30 s; not killed (D7)" }
        Get-Content $hout | ForEach-Object { Say "  holder| $_" }
        Get-Content $herr -ErrorAction SilentlyContinue | Select-Object -First 5 | ForEach-Object { Say "  holder!| $_" }
        Bnd "$nm-after" 10 'cmd.exe' '/c dir X:\' | Out-Null
    }
    Show-Err $nm 4
}

'e1ctrl' {
    # CTRL_BREAK to serve's process group in this console (see ctrlsend.c): the console path of ds_wait.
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
    $v = & $BOUNDED -TimeoutSec 60 -Out (Join-Path $RUN 'e1c-driver.txt') -Cmd $exe -ArgList "`"$out`" `"$err`" `"`"`"$SERVE`"`" `"`"$e1img`"`" X: --mapping $Mapping`"" -WorkDir $RUN
    Say "  -> $v"
    Get-Content (Join-Path $RUN 'e1c-driver.txt') | ForEach-Object { Say "  | $_" }
    Get-Content $out | ForEach-Object { Say "  serve| $_" }
    Wait-Gone 'X:' | Out-Null
    Show-Err 'e1c' 4
}

'u1' {
    # The volume removed from outside (dokanctl /u): serve must notice, tear down and end CLOSED CLEAN.
    $ctl = Join-Path ([Environment]::GetEnvironmentVariable('DokanLibrary2', 'Machine')) 'dokanctl.exe'
    if (Start-Serve 'u1' 'plain.chonk' 'X:') {
        BndPs 'u1-io' 60 'mountio.ps1' '-Drive X:' | Out-Null
        $p = $script:live['u1'].Proc
        $t = Get-Date
        Bnd 'u1-unmount' 20 $ctl '/u X' | Out-Null
        $done = $p.WaitForExit(15000)
        Say ("serve u1 ended on its own: {0}, exit code {1}, {2:N2} s after the unmount command" -f $done, $(if ($done) { $p.ExitCode }), ((Get-Date) - $t).TotalSeconds)
        Get-Content (Join-Path $RUN 'u1.out') | ForEach-Object { Say "  serve| $_" }
    }
    Stop-Serve 'u1'; Wait-Gone 'X:' | Out-Null; Show-Err 'u1' 4
}

'd1' {
    # K8 / D9: dokan2.dll is loaded from System32 only; a planted dokan2.dll beside the exe is not.
    $want = Join-Path ([Environment]::SystemDirectory) 'dokan2.dll'
    Say "expected: $want"
    if (Start-Serve 'd1' 'plain.chonk' 'X:') {
        $ready = @((Get-Content (Join-Path $RUN 'd1.out')) -match '^READY')[0]
        $got = ($ready -replace '.*dll=(.*) dll_modules=.*', '$1')
        Say "GetModuleFileNameW of the loaded dokan2.dll: $got"
        Say "equals System32\dokan2.dll: $($got -ieq $want); modules named dokan2.dll in the process: $(($ready -replace '.*dll_modules=', ''))"
    }
    Stop-Serve 'd1'; Wait-Gone 'X:' | Out-Null
    Say '=== planted decoy: a stand-in dokan2.dll beside a copy of serve-dokany.exe'
    $dir = Join-Path $RUN 'decoy'
    Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory $dir | Out-Null
    $bat = Join-Path $RUN 'build-decoy.bat'
    $vw = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vcvars = Join-Path (& $vw -latest -products * -property installationPath) 'VC\Auxiliary\Build\vcvars64.bat'
    "@echo off`r`ncall `"$vcvars`" >nul`r`ncd /d `"$dir`"`r`ncl /nologo /LD `"$PSScriptRoot\decoy.c`" /Fe:dokan2.dll user32.lib" | Set-Content -Encoding ASCII $bat
    cmd /c "`"$bat`" 2>&1" | Select-Object -Last 3 | ForEach-Object { Say "  | $_" }
    Say "decoy built: $(Test-Path (Join-Path $dir 'dokan2.dll'))"
    Copy-Item $SERVE (Join-Path $dir 'serve-dokany.exe')
    $mark = Join-Path $RUN 'decoy-loaded.txt'
    Remove-Item $mark -ErrorAction SilentlyContinue
    $env:R5_DECOY_MARK = $mark
    $SERVE = Join-Path $dir 'serve-dokany.exe'
    if (Start-Serve 'd1c' 'plain.chonk' 'X:') {
        $ready = @((Get-Content (Join-Path $RUN 'd1c.out')) -match '^READY')[0]
        Say "decoy marker file written (decoy DllMain ran): $(Test-Path $mark)"
        Say ("loaded module: " + ($ready -replace '.*dll=(.*) dll_modules=.*', '$1'))
    }
    Stop-Serve 'd1c'; Wait-Gone 'X:' | Out-Null
}

'e1hold' {
    # K5 session A: serve on X: with the stop event $Arg (`Local\...` or `Global\...`), or `ctl` (a Local\ event no one sets: the
    # stop comes from `dokanctl /u X` in u2stop). Ends when serve ends by itself, the release file shows, or after 100 s.
    $tag = if ($Arg -eq 'ctl') { 'ctl' } elseif ($Arg -like 'Global\*') { 'global' } else { 'local' }
    $nm = "k5-$Layer-$tag"
    $evt = if ($Arg -eq 'ctl') { 'Local\r6-k5ctl' } else { $Arg }
    Remove-Item (Join-Path $RUN 'k5.release') -ErrorAction SilentlyContinue
    if (Start-Serve $nm 'plain.chonk' 'X:' "--stop-event $evt") {
        BndPs "$nm-io" 60 'mountio.ps1' '-Drive X:' | Out-Null
        Say "HOLDING with event $evt (session id $((Get-Process -Id $PID).SessionId)); waiting for stop or $RUN\k5.release"
        $p = $script:live[$nm].Proc
        $t = Get-Date
        while (-not $p.HasExited -and -not (Test-Path (Join-Path $RUN 'k5.release')) -and ((Get-Date) - $t).TotalSeconds -lt 100) { Start-Sleep -Milliseconds 20 }
        if ($p.HasExited) { Say ("serve exited on its own, code {0}, {1:N2} s after HOLDING" -f $p.ExitCode, ((Get-Date) - $t).TotalSeconds) }
    }
    Stop-Serve $nm
    Wait-Gone 'X:' | Out-Null
    Show-Err $nm 4
}

'e1stop' {
    # K5 session B: opens and sets the event $Arg; times how long the mount takes to go.
    $evt = $null
    try { $evt = [System.Threading.EventWaitHandle]::OpenExisting($Arg); Say "OpenExisting($Arg): ok (session id $((Get-Process -Id $PID).SessionId))" }
    catch { Say "OpenExisting($Arg): $($_.Exception.GetType().Name): $($_.Exception.Message.Split([char]10)[0].Trim())" }
    if ($evt) {
        $sw = [Diagnostics.Stopwatch]::StartNew()
        $evt.Set() | Out-Null
        Say 'event set'
        Wait-Gone 'X:' 10 | Out-Null
        Say ('elapsed from Set() to mount gone: {0:N0} ms' -f $sw.Elapsed.TotalMilliseconds)
    }
    New-Item -ItemType File -Force (Join-Path $RUN 'k5.release') | Out-Null
}

'u2stop' {
    # K5 session B, Dokany: `dokanctl /u X` against the serve held by `e1hold -Arg ctl` in another SSH connection.
    $ctl = Join-Path ([Environment]::GetEnvironmentVariable('DokanLibrary2', 'Machine')) 'dokanctl.exe'
    Say "session id $((Get-Process -Id $PID).SessionId); dokanctl /l:"
    Bnd 'u2-list' 20 $ctl '/l' | Out-Null
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $v = Bnd 'u2-unmount' 20 $ctl '/u X'
    Say ('dokanctl /u X returned after {0:N0} ms ({1})' -f $sw.Elapsed.TotalMilliseconds, $v)
    Wait-Gone 'X:' 10 | Out-Null
    Say ('elapsed from the command start to mount gone: {0:N0} ms' -f $sw.Elapsed.TotalMilliseconds)
    New-Item -ItemType File -Force (Join-Path $RUN 'k5.release') | Out-Null
}

'k7hold' {
    # K7 session A: one mount form -Arg letter|mm|session|dir-absent|dir-empty|dir-nonempty; mounts, uses it here, holds until k7.release.
    $form = ($Arg -split '-')[0]
    $state = if ($Arg -like 'dir-*') { ($Arg -split '-')[1] } else { '' }
    $nm = "k7-$Arg"
    $d = Join-Path $R6 'scratch\k7\d'
    $mp = 'X:'
    Remove-Item (Join-Path $RUN 'k7.release') -ErrorAction SilentlyContinue
    $ctl = Join-Path ([Environment]::GetEnvironmentVariable('DokanLibrary2', 'Machine')) 'dokanctl.exe'
    if ($form -eq 'dir') {
        $mp = $d
        New-Item -ItemType Directory -Force (Split-Path $d) | Out-Null
        Remove-Item -Recurse -Force $d -ErrorAction SilentlyContinue
        if ($state -ne 'absent') { New-Item -ItemType Directory $d | Out-Null }
        if ($state -eq 'nonempty') { Set-Content (Join-Path $d 'inside.txt') 'x' }
        Say "=== mount point $d, state before: $state; exists=$(Test-Path $d); entries=$((Get-ChildItem $d -Force -ErrorAction SilentlyContinue | ForEach-Object Name) -join ',')"
    }
    $before = ([IO.DriveInfo]::GetDrives() | ForEach-Object { $_.Name }) -join ' '
    Say "session id $((Get-Process -Id $PID).SessionId); drives before: $before"
    $ok = Start-Serve $nm 'plain.chonk' $mp "--mount-form $form"
    $after = ([IO.DriveInfo]::GetDrives() | ForEach-Object { $_.Name }) -join ' '
    Say "drives after: $after"
    Bnd "$nm-dokanctl-l" 20 $ctl '/l' | Out-Null
    if ($ok) {
        Bnd "$nm-dir" 10 'cmd.exe' "/c dir `"$mp\`"" | Out-Null
        BndPs "$nm-io" 60 'mountio.ps1' "-Drive $mp" | Out-Null
        if ($form -eq 'dir') { Bnd "$nm-attr" 10 'cmd.exe' "/c dir /al `"$(Split-Path $d)`"" | Out-Null }
        Say "HOLDING $Arg at $mp (session id $((Get-Process -Id $PID).SessionId)); waiting for $RUN\k7.release"
        $t = Get-Date
        while (-not (Test-Path (Join-Path $RUN 'k7.release')) -and ((Get-Date) - $t).TotalSeconds -lt 120) { Start-Sleep -Milliseconds 200 }
    } else { Say "NOHOLD ${Arg}: not mounted" }
    Stop-Serve $nm
    if ($form -eq 'dir') {
        Start-Sleep -Milliseconds 500
        $v = & $BOUNDED -TimeoutSec 10 -Out (Join-Path $RUN 'k7-after.txt') -Cmd $PSF -ArgList "$PSARGS `"$(Join-Path $PSScriptRoot 'testpath.ps1')`" -Drive $d" -WorkDir $R5
        Say "after stop: Test-Path $d -> $(Get-Content (Join-Path $RUN 'k7-after.txt') -ErrorAction SilentlyContinue) ($v)"
        Bnd "$nm-after-attr" 10 'cmd.exe' "/c dir /al `"$(Split-Path $d)`"" | Out-Null
        Bnd "$nm-after-dir" 10 'cmd.exe' "/c dir /a `"$d`"" | Out-Null
        Bnd "$nm-after-reparse" 10 'fsutil.exe' "reparsepoint query `"$d`"" | Out-Null
        Bnd 'k7-dokanctl-l-after' 20 $ctl '/l' | Out-Null
    } else {
        Wait-Gone $mp | Out-Null
        Say "drives after the stop: $(([IO.DriveInfo]::GetDrives() | ForEach-Object { $_.Name }) -join ' ')"
        Bnd 'k7-dokanctl-l-after' 20 $ctl '/l' | Out-Null
    }
    Show-Err $nm 6
}

'k7peek' {
    # K7 session B: what another SSH logon session sees of the mount k7hold made; then releases A.
    $case = ($Arg -split '@')[0]
    $form = ($case -split '-')[0]
    $mp = if ($Arg -like '*@*') { ($Arg -split '@', 2)[1] } elseif ($form -eq 'dir') { Join-Path $R6 'scratch\k7\d' } else { 'X:' }
    $ctl = Join-Path ([Environment]::GetEnvironmentVariable('DokanLibrary2', 'Machine')) 'dokanctl.exe'
    Say "this session id: $((Get-Process -Id $PID).SessionId); case=$case mount=$mp"
    Say "drives seen from B: $(([IO.DriveInfo]::GetDrives() | ForEach-Object { $_.Name }) -join ' ')"
    Bnd 'k7-peek-dokanctl-l' 20 $ctl '/l' | Out-Null
    BndPs 'k7-peek-tp' 10 'testpath.ps1' "-Drive $mp" | Out-Null
    Bnd 'k7-peek-dir' 10 'cmd.exe' "/c dir `"$mp\`"" | Out-Null
    BndPs 'k7-peek-io' 60 'mountio.ps1' "-Drive $mp" | Out-Null
    New-Item -ItemType File -Force (Join-Path $RUN 'k7.release') | Out-Null
    Say 'released session A'
}

{ $_ -in 'k9', 'k9ntfs' } {
    # K9: 2,000 empty files made on the volume, GetFiles x3, opens in stored and in random case (spelling cost). Not a benchmark.
    if ($Probe -eq 'k9ntfs') {
        $dir = Join-Path $R6 'scratch\k9ntfs'
        Remove-Item -Recurse -Force $dir -ErrorAction SilentlyContinue
        New-Item -ItemType Directory -Force $dir | Out-Null
        BndPs 'k9ntfs-out' 300 'listing.ps1' "-Dir `"$dir`" -Label ntfs" | Out-Null
        Remove-Item -Recurse -Force $dir -ErrorAction SilentlyContinue
    } else {
        $nm = "k9-$Layer-$Mapping"
        if (Start-Serve $nm 'plain.chonk' 'X:') {
            Test-VolumeCap 'X:' '' | Out-Null
            BndPs "$nm-out" 600 'listing.ps1' "-Dir X:\k9 -Label $Layer-$Mapping" | Out-Null
        }
        Stop-Serve $nm; Wait-Gone 'X:' | Out-Null; Show-Err $nm 4
    }
}

'p4' {
    # C7 loop (D6 a): a 1 MiB file rewritten in place in 64 KiB writes for 45 s, no Flush(true); image size at the stop.
    $nm = "p4-$Layer"
    $imgFile = Join-Path $RUN "$nm.chonk"   # not $img: PowerShell names are case-insensitive and lib.ps1 has $IMG
    if (Start-Serve $nm 'plain.chonk' 'X:') {
        Test-VolumeCap 'X:' '' | Out-Null
        BndPs "$nm-out" 150 'p4loop.ps1' "-Drive X: -Image `"$imgFile`" -Seconds 45" | Out-Null
    }
    Stop-Serve $nm; Wait-Gone 'X:' | Out-Null
    $len = (Get-Item $imgFile).Length
    Say ("IMAGE {0} bytes = {1:N2} MiB; limit 14680064; within={2}" -f $len, ($len / 1MB), ($len -le 14680064))
    Show-Err $nm 4
}

default { Say "unknown probe $Probe" }
}
} finally { Stop-All }
