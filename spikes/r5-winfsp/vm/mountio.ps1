<#
 Write a 1 MiB pseudo-random file on a mounted drive, read it back and compare
 SHA-256. Run only through bounded.ps1 (it touches a mount).
   mountio.ps1 -Drive M: [-Name io.bin]
#>
param([Parameter(Mandatory)][string]$Drive, [string]$Name = 'io.bin')
$ErrorActionPreference = 'Stop'
$buf = New-Object byte[] (1MB)
(New-Object System.Random 12345).NextBytes($buf)
$want = [BitConverter]::ToString([System.Security.Cryptography.SHA256]::Create().ComputeHash($buf))
$path = Join-Path "$Drive\" $Name
[System.IO.File]::WriteAllBytes($path, $buf)
$back = [System.IO.File]::ReadAllBytes($path)
$got = [BitConverter]::ToString([System.Security.Cryptography.SHA256]::Create().ComputeHash($back))
"wrote $($buf.Length) B, read $($back.Length) B, sha256 equal=$($want -eq $got)"
Remove-Item $path
"removed, exists=$(Test-Path $path)"
if ($want -ne $got) { exit 1 }
