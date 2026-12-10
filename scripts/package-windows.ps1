# Builds the Windows build input of a release: chonkfs-app.exe and chonkfs.exe (the real Dokany
# adapter, never the stub), the tree lunepack packs, lunepack's runtime, launcher stub and update
# window UI, and the zip that scripts/release-pack.py takes. The Windows half of
# .github/workflows/release.yml's `windows` job, runnable by hand on any Windows machine with MSVC. It works on
# Windows PowerShell 5.1 (a hosted runner has pwsh, the VM has only 5.1).
#
#   powershell -File scripts/package-windows.ps1 [-Version <x.y.z[-rc.N]>] [-OutDir <dir>]
#       [-DokanyDir <dir>] [-Epoch <unix time>] [-ProveMarker]
#
#   -Version     the version the input is for; default the workspace version. A release passes the
#                tag's (without the v), so a release candidate says -rc.N.
#   -OutDir      where the zip and its .sha256 go (must not exist or be empty); default
#                target\package-windows\dist, which is emptied with the scratch folder on each run.
#   -DokanyDir   a folder holding include\dokan\{dokan.h,fileinfo.h,public.h}: the installed SDK
#                (the DokanLibrary2 variable, the default) or the three headers staged from Dokany's
#                source at the pinned commit (the workflow). The build fails without them: it never
#                falls back to the stub adapter.
#   -Epoch       SOURCE_DATE_EPOCH of the input; default the commit time of HEAD (a copy of the tree
#                with no .git needs it given, and it must equal the macOS input's).
#   -ProveMarker also builds the stub adapter into target\stub-control and shows that the marker
#                differs: a one-off proof that the check below can tell the two apart.
#
# The real-adapter check: the Dokany shim (crates/chonkfs-mount-dokany/csrc) resolves its functions
# by name with GetProcAddress, so the string DokanCreateFileSystem is in the CLI only when the shim
# was compiled. A CLI without it is the stub, and the script stops.
#
# Output: <OutDir>\chonkfs-<version>-windows-x64-build.zip and .sha256.
param(
    [string]$Version = '',
    [string]$OutDir = '',
    [string]$DokanyDir = '',
    [string]$Epoch = '',
    [switch]$ProveMarker
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Marker = 'DokanCreateFileSystem'

function Run([string]$what, [scriptblock]$cmd) {
    & $cmd
    if ($LASTEXITCODE -ne 0) { throw "$what failed (exit $LASTEXITCODE)" }
}

# Whether the file holds the marker's bytes (as text: the shim's string literal is ASCII).
function Has-Marker([string]$path) {
    $bytes = [IO.File]::ReadAllBytes($path)
    return [Text.Encoding]::GetEncoding(28591).GetString($bytes).Contains($Marker)
}

$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Set-Location $root

# The workspace version: the first `version = "..."` under [workspace.package].
$cargo = Get-Content -LiteralPath (Join-Path $root 'Cargo.toml')
$inPackage = $false
$workspace = ''
foreach ($line in $cargo) {
    if ($line -match '^\[') { $inPackage = ($line -eq '[workspace.package]'); continue }
    if ($inPackage -and $line -match '^version = "([0-9]+\.[0-9]+\.[0-9]+)"$') { $workspace = $Matches[1]; break }
}
if ($workspace -eq '') { throw 'cannot read the workspace version' }
if ($Version -eq '') { $Version = $workspace }
if ($Version -notmatch '^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$') { throw "bad version: $Version" }
if (($Version -replace '-rc\.[0-9]+$', '') -ne $workspace) { throw "version $Version is not the workspace version $workspace" }
$channel = if ($Version -like '*-rc.*') { 'beta' } else { 'stable' }

$scratch = Join-Path $root 'target\package-windows'
$defaultOut = Join-Path $scratch 'dist'
if ($OutDir -eq '') { $OutDir = $defaultOut }
$OutDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDir)
# The default OutDir lies inside the scratch folder, which is removed below before anything is
# written, so a rerun may find the last run's zip there; any other OutDir must be new or empty.
if ($OutDir -ne $defaultOut -and (Test-Path -LiteralPath $OutDir)) {
    if (-not (Test-Path -LiteralPath $OutDir -PathType Container) -or @(Get-ChildItem -Force -LiteralPath $OutDir).Count -ne 0) {
        throw "$OutDir exists and is not an empty directory"
    }
}

if ($Epoch -eq '') {
    try { $Epoch = (git log -1 --format=%ct HEAD 2>$null | Out-String).Trim() } catch { $Epoch = '' }
}
if ($Epoch -notmatch '^[0-9]+$') { throw 'no SOURCE_DATE_EPOCH: this is not a git checkout; pass -Epoch' }

if ($DokanyDir -eq '') { $DokanyDir = $env:DokanLibrary2 }
if (-not $DokanyDir) { throw 'no Dokany headers: pass -DokanyDir (or install Dokany 2 with its development files)' }
foreach ($header in 'dokan.h', 'fileinfo.h', 'public.h') {
    if (-not (Test-Path -LiteralPath (Join-Path $DokanyDir "include\dokan\$header") -PathType Leaf)) {
        throw "$DokanyDir\include\dokan\$header is missing"
    }
}

# Our own scratch folder under target\ (ignored by git); nothing else is ever removed.
if (Test-Path -LiteralPath $scratch) { Remove-Item -Recurse -Force -LiteralPath $scratch }
New-Item -ItemType Directory -Force -Path $scratch | Out-Null

# 1. The App and the CLI, against the real Dokany headers.
$env:CHONKFS_DOKANY_DIR = $DokanyDir
$env:CHONKFS_REQUIRE_DOKANY = '1'
Run 'cargo build' { cargo build --locked --release -p chonkfs-cli -p chonkfs-app }
$exe = Join-Path $root 'target\release'
foreach ($name in 'chonkfs-app.exe', 'chonkfs.exe') {
    $bytes = [IO.File]::ReadAllBytes((Join-Path $exe $name))
    if ($bytes.Length -lt 64 -or $bytes[0] -ne 0x4D -or $bytes[1] -ne 0x5A) { throw "$name is not a PE file (no MZ)" }
}

# 2. The real adapter, not the stub.
if (-not (Has-Marker (Join-Path $exe 'chonkfs.exe'))) {
    throw "chonkfs.exe does not hold ${Marker}: this is the stub adapter, not a release"
}
Write-Output "real adapter: chonkfs.exe holds $Marker"
if ($ProveMarker) {
    # A build with no usable headers is the stub. It goes to a target folder of its own, so the
    # release build above is never touched.
    $env:CHONKFS_DOKANY_DIR = 'C:\nonexistent'
    Remove-Item Env:CHONKFS_REQUIRE_DOKANY
    $stubTarget = Join-Path $root 'target\stub-control'
    Run 'the stub control build' { cargo build --locked --release -p chonkfs-cli --target-dir $stubTarget }
    if (Has-Marker (Join-Path $stubTarget 'release\chonkfs.exe')) { throw "the stub chonkfs.exe holds ${Marker}: the check proves nothing" }
    Write-Output "stub control: the stub chonkfs.exe does not hold $Marker"
    $env:CHONKFS_DOKANY_DIR = $DokanyDir
    $env:CHONKFS_REQUIRE_DOKANY = '1'
}

# 3. lunepack's runtime, stub and UI from the pinned source, in a child process of their own: the
# script sets CARGO_TARGET_DIR and clears RUSTFLAGS, which must not reach anything else here.
$lunepackOut = Join-Path $scratch 'lunepack-out'
Run 'build-lunepack.ps1' { powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'build-lunepack.ps1') -OutDir $lunepackOut }

# 4. The tree lunepack packs, and the folder it places beside it.
$stage = Join-Path $scratch 'stage'
$tree = Join-Path $stage 'tree'
New-Item -ItemType Directory -Force -Path $tree, (Join-Path $stage 'lunepack'), (Join-Path $tree 'licenses\dokany') | Out-Null
Copy-Item -LiteralPath (Join-Path $exe 'chonkfs-app.exe'), (Join-Path $exe 'chonkfs.exe') -Destination $tree
Copy-Item -LiteralPath (Join-Path $root 'packaging\chonkfs.png') -Destination $tree
Copy-Item -LiteralPath (Join-Path $root 'NOTICE'), (Join-Path $root 'LICENSE-MIT'), (Join-Path $root 'LICENSE-APACHE') -Destination $tree
Copy-Item -Path (Join-Path $root 'apps\desktop\assets\licenses\*.txt') -Destination (Join-Path $tree 'licenses')
Copy-Item -Path (Join-Path $root 'licenses\dokany\*') -Destination (Join-Path $tree 'licenses\dokany')
foreach ($f in 'lunepack-runtime.exe', 'lunepack-stub.exe', 'lunepack-ui.exe') {
    Copy-Item -LiteralPath (Join-Path $lunepackOut $f) -Destination (Join-Path $stage "lunepack\$f")
}
$rev = (Get-Content -LiteralPath (Join-Path $lunepackOut 'lunepack-rev.txt') -Raw).Trim()
$info = @(
    'format=1', "version=$Version", 'target=windows-x86_64',
    'config=packaging/lunepack.toml', "channel=$channel", 'entry=chonkfs-app.exe', 'tree=tree',
    'runtime=lunepack/lunepack-runtime.exe', 'stub=lunepack/lunepack-stub.exe',
    'ui=lunepack/lunepack-ui.exe', "lunepack_rev=$rev", "source_date_epoch=$Epoch"
) -join "`n"
[IO.File]::WriteAllText((Join-Path $stage 'BUILD-INFO.txt'), "$info`n")

# 5. The zip, written entry by entry: Compress-Archive and CreateFromDirectory of 5.1 write
# backslashes into the entry names, which the pack job reads as part of a name.
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
$zipName = "chonkfs-$Version-windows-x64-build.zip"
$zipPath = Join-Path $OutDir $zipName
$base = (Resolve-Path -LiteralPath $stage).Path.TrimEnd('\')
$archive = [IO.Compression.ZipFile]::Open($zipPath, 'Create')
try {
    foreach ($file in Get-ChildItem -Recurse -File -LiteralPath $base | Sort-Object FullName) {
        $name = $file.FullName.Substring($base.Length + 1).Replace('\', '/')
        [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $file.FullName, $name, 'Optimal')
    }
} finally { $archive.Dispose() }
$digest = (Get-FileHash -Algorithm SHA256 -LiteralPath $zipPath).Hash.ToLowerInvariant()
[IO.File]::WriteAllText("$zipPath.sha256", "$digest  $zipName`n")
Write-Output "package-windows: $zipPath"
Write-Output "sha256: $digest"
