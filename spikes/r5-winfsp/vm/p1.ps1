<# P1: 100 MiB write then read, 3 runs, in -Dir. Random bytes (incompressible: the core's worst case). #>
param([Parameter(Mandatory)][string]$Dir, [int]$Runs = 3)
$buf = New-Object byte[] (100MB)
(New-Object System.Random 99).NextBytes($buf)
$f = Join-Path $Dir 'p1.bin'
for ($i = 1; $i -le $Runs; $i++) {
    $w = Measure-Command { [System.IO.File]::WriteAllBytes($f, $buf) }
    $r = Measure-Command { $back = [System.IO.File]::ReadAllBytes($f) }
    $ok = ($back.Length -eq $buf.Length)
    '{0} run {1}: write {2:N2} s ({3:N0} MiB/s), read {4:N2} s ({5:N0} MiB/s), length ok={6}' -f $Dir, $i, $w.TotalSeconds, (100 / $w.TotalSeconds), $r.TotalSeconds, (100 / $r.TotalSeconds), $ok
    $back = $null
    Remove-Item $f
}
