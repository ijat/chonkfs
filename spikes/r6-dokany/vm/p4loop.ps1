<#
 C7 loop on a mount (plan step 5, D6 a): create a 1 MiB file of random bytes, then for -Seconds rewrite it in place in
 64 KiB writes from the same source (open, 16 writes, close; no Flush(true)); count rewrites; sample the image file's
 length every 5 s (the image is a host file, not on the mount); at the end compare the file with the source.
 Same shape as the Linux loop (`dd bs=64k conv=notrunc` of a 1 MiB source over the file, 45 s). Run only through bounded.ps1.
   p4loop.ps1 -Drive X: -Image <image path> [-Seconds 45]
#>
param([Parameter(Mandatory)][string]$Drive, [Parameter(Mandatory)][string]$Image, [int]$Seconds = 45)
$ErrorActionPreference = 'Stop'
$src = New-Object byte[] (1MB)
(New-Object System.Random 4242).NextBytes($src)
$path = Join-Path "$Drive\" 'p4.bin'
[System.IO.File]::WriteAllBytes($path, $src)
"P4 created $path $((Get-Item $path).Length) B; image $((Get-Item $Image).Length) B"
$n = 0
$sw = [Diagnostics.Stopwatch]::StartNew()
$next = 5
$chunk = 65536
while ($sw.Elapsed.TotalSeconds -lt $Seconds) {
    $fs = New-Object System.IO.FileStream($path, 'Open', 'Write', 'ReadWrite', 1)   # bufferSize 1: no .NET buffering, each Write goes to the file
    try { for ($o = 0; $o -lt $src.Length; $o += $chunk) { $fs.Write($src, $o, $chunk) } } finally { $fs.Dispose() }
    $n++
    if ($sw.Elapsed.TotalSeconds -ge $next) {
        "P4 t={0:N1}s rewrites={1} image={2} B" -f $sw.Elapsed.TotalSeconds, $n, (Get-Item $Image).Length
        $next += 5
    }
}
"P4 rewrites=$n in {0:N1} s ({1:N1}/s); written {2:N0} B; image {3} B" -f $sw.Elapsed.TotalSeconds, ($n / $sw.Elapsed.TotalSeconds), ($n * $src.Length), (Get-Item $Image).Length
$back = [System.IO.File]::ReadAllBytes($path)
$h = [System.Security.Cryptography.SHA256]::Create()
"P4 final content equals source: $([BitConverter]::ToString($h.ComputeHash($back)) -eq [BitConverter]::ToString($h.ComputeHash($src))); length $($back.Length)"
