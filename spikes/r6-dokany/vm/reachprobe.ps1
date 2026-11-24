<#
 W-N1 body (step 3): the name zoo of names.chonk (/names) on a mount: is each name listed, does File.Exists / ReadAllText
 find it (plain path and \\?\), can it be deleted. One line per name:
   WN1|<cfg>|<name>|chars=<n>|listed=<b>|plain=<b>|unc=<b>|read=<ok|ERR...>|delete=<ok|ERR...>|exists-after=<b>
 Run only through bounded.ps1. The mounted copy is private to the run, so deleting is harmless.
   reachprobe.ps1 -Drive X: -Cfg winfsp-v2-cap255
#>
param([Parameter(Mandatory)][string]$Drive, [Parameter(Mandatory)][string]$Cfg)
$ErrorActionPreference = 'Continue'
$root = "\\?\$Drive\names"
$e = [string][char]0x00E9
$nfd = 'e' + [char]0x0301
$euro = [string][char]0x20AC
# label -> sub-directory under \names, file name (r5 n1.ps1's list)
$cases = [ordered]@{
    'colon' = @('', 'a:b'); 'question' = @('', 'q?'); 'star' = @('', 's*'); 'lt' = @('', 'lt<'); 'gt' = @('', 'gt>')
    'pipe' = @('', 'pipe|'); 'quote' = @('', 'quo"te'); 'backslash' = @('', 'back\slash')
    'trail-dot' = @('', 'trail.'); 'trail-space' = @('', 'trail ')
    'CON' = @('', 'CON'); 'nul.txt' = @('', 'nul.txt'); 'aux' = @('', 'aux'); 'plain' = @('', 'plain.txt')
    'nfc' = @('nfc', "$e.txt"); 'nfd' = @('nfd', "$nfd.txt")
    'ascii255' = @('', ('a' * 255)); 'euro85(255B)' = @('', ($euro * 85))
}
function Try-It([scriptblock]$b) { try { & $b } catch { "ERR " + $_.Exception.GetType().Name + ": " + $_.Exception.Message.Split("`n")[0].Trim() } }

$listing = @{}
foreach ($sub in '', 'nfc', 'nfd') {
    $dir = if ($sub) { "$root\$sub" } else { $root }
    $listing[$sub] = Try-It { @((New-Object IO.DirectoryInfo $dir).EnumerateFileSystemInfos() | ForEach-Object { $_.Name }) }
    "WN1-LIST|$Cfg|$(if ($sub) { $sub } else { '(names)' })|count=$(@($listing[$sub]).Count)|$(if ($listing[$sub] -is [string]) { $listing[$sub] } else { 'enumerated' })"
}
$rows = @()
foreach ($k in $cases.Keys) {
    $sub = $cases[$k][0]; $n = $cases[$k][1]
    $rel = if ($sub) { "$sub\$n" } else { $n }
    $listed = @($listing[$sub]) -contains $n
    $plain = Try-It { [System.IO.File]::Exists("$Drive\names\$rel") }
    $unc = Try-It { [System.IO.File]::Exists("$root\$rel") }
    $read = Try-It { $t = [System.IO.File]::ReadAllText("$root\$rel"); 'ok' }
    $rows += [pscustomobject]@{ K = $k; Rel = $rel; Chars = $n.Length; Listed = $listed; Plain = $plain; Unc = $unc; Read = $read }
}
foreach ($r in $rows) {
    $del = Try-It { [System.IO.File]::Delete("$root\$($r.Rel)"); 'ok' }
    $after = Try-It { [System.IO.File]::Exists("$root\$($r.Rel)") }
    "WN1|$Cfg|$($r.K)|chars=$($r.Chars)|listed=$($r.Listed)|plain=$($r.Plain)|unc=$($r.Unc)|read=$($r.Read)|delete=$del|exists-after=$after"
}
