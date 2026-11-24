<#
 K9 (plan step 5): listing and spelling cost on one directory. Makes -Count empty files in -Dir, times
 [IO.Directory]::GetFiles three times, then three rounds of -Opens opens: names in their stored spelling, names with
 random letter case (same indexes). A case-insensitive volume answers both; under mapping v2 the random-case open
 costs one `readdir` scan per path component (D4). Not a benchmark: the machine is a VM, times are cache-dominated.
 Run only through bounded.ps1.
   listing.ps1 -Dir X:\k9 -Label winfsp-v2 [-Count 2000] [-Opens 200]
#>
param([Parameter(Mandatory)][string]$Dir, [string]$Label = '', [int]$Count = 2000, [int]$Opens = 200)
$ErrorActionPreference = 'Stop'
New-Item -ItemType Directory -Force $Dir | Out-Null
$names = 0..($Count - 1) | ForEach-Object { 'file{0:D4}.txt' -f $_ }
$sw = [Diagnostics.Stopwatch]::StartNew()
foreach ($n in $names) { [System.IO.File]::Create((Join-Path $Dir $n)).Dispose() }
"K9 $Label create $Count files: {0:N2} s" -f $sw.Elapsed.TotalSeconds
for ($i = 1; $i -le 3; $i++) {
    $sw.Restart()
    $got = [System.IO.Directory]::GetFiles($Dir)
    "K9 $Label GetFiles run ${i}: {0:N1} ms, {1} entries" -f $sw.Elapsed.TotalMilliseconds, $got.Length
}
function Flip([string]$s, [System.Random]$r) {
    -join ($s.ToCharArray() | ForEach-Object { if ($r.Next(2) -eq 1) { [char]::ToUpperInvariant($_) } else { $_ } })
}
for ($i = 1; $i -le 3; $i++) {
    $rnd = New-Object System.Random (100 + $i)
    $idx = 1..$Opens | ForEach-Object { $rnd.Next($Count) }
    $stored = $idx | ForEach-Object { Join-Path $Dir $names[$_] }
    $mixed = $idx | ForEach-Object { Join-Path $Dir (Flip $names[$_] $rnd) }
    foreach ($set in @(@('stored', $stored), @('random-case', $mixed))) {
        $fail = 0
        $sw.Restart()
        foreach ($p in $set[1]) {
            try { [System.IO.File]::Open($p, 'Open', 'Read', 'ReadWrite').Dispose() } catch { $fail++ }
        }
        "K9 $Label opens $($set[0]) run ${i}: {0:N0} ms for $Opens ({1:N2} ms each), failures $fail" -f $sw.Elapsed.TotalMilliseconds, ($sw.Elapsed.TotalMilliseconds / $Opens)
    }
}
