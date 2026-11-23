<# N1: the name zoo on names.chonk (/names) and what a fresh create of each name does. Run only bounded. #>
param([Parameter(Mandatory)][string]$Drive)
$ErrorActionPreference = 'Continue'
$root = "\\?\$Drive\names"
$e = [string][char]0x00E9
$nfd = 'e' + [char]0x0301
$euro = [string][char]0x20AC
# label -> sub-directory under \names (and \names2), file name
$cases = [ordered]@{
    'colon' = @('', 'a:b'); 'question' = @('', 'q?'); 'star' = @('', 's*'); 'lt' = @('', 'lt<'); 'gt' = @('', 'gt>')
    'pipe' = @('', 'pipe|'); 'quote' = @('', 'quo"te'); 'backslash' = @('', 'back\slash')
    'trail-dot' = @('', 'trail.'); 'trail-space' = @('', 'trail ')
    'CON' = @('', 'CON'); 'nul.txt' = @('', 'nul.txt'); 'aux' = @('', 'aux'); 'plain' = @('', 'plain.txt')
    'nfc' = @('nfc', "$e.txt"); 'nfd' = @('nfd', "$nfd.txt")
    'ascii255' = @('', ('a' * 255)); 'euro85(255B)' = @('', ($euro * 85))
}
function Try-It([scriptblock]$b) { try { & $b } catch { "ERR " + $_.Exception.GetType().Name + ": " + $_.Exception.Message.Split("`n")[0].Trim() } }

"--- per name: File.Exists(plain path) | File.Exists(\\?\ path) | ReadAllText(\\?\) | create same name under \\?\$Drive\names2 | exists after"
$null = New-Item -ItemType Directory -Path "$Drive\names2\nfc", "$Drive\names2\nfd" -Force -ErrorAction SilentlyContinue
foreach ($k in $cases.Keys) {
    $sub = $cases[$k][0]; $n = $cases[$k][1]
    $rel = if ($sub) { "$sub\$n" } else { $n }
    $plain = Try-It { [System.IO.File]::Exists("$Drive\names\$rel") }
    $unc = Try-It { [System.IO.File]::Exists("$root\$rel") }
    $read = Try-It { $t = [System.IO.File]::ReadAllText("$root\$rel"); 'ok "' + $t.Trim() + '"' }
    $mk = Try-It { [System.IO.File]::WriteAllText("\\?\$Drive\names2\$rel", 'new'); 'ok' }
    $back = Try-It { [System.IO.File]::Exists("\\?\$Drive\names2\$rel") }
    "N1|$k|chars=$($n.Length)|plain=$plain|unc=$unc|read=$read|create=$mk|exists-after=$back"
}
"--- over-long names must be refused"
Try-It { [System.IO.File]::WriteAllText("\\?\$Drive\names2\" + ('b' * 256), 'x'); 'created 256 ASCII bytes' }
Try-It { [System.IO.File]::WriteAllText("\\?\$Drive\names2\" + ($euro * 86), 'x'); 'created 86 x 3 bytes = 258 B' }
"--- names2 listing (cmd dir /b)"
cmd /c "chcp 65001 >nul & dir /b $Drive\names2 $Drive\names2\nfc $Drive\names2\nfd 2>&1"
