<# X1: symlink, hard links and xattrs of names.chonk as Windows sees them with ReparsePoints = 0. #>
param([Parameter(Mandatory)][string]$Drive)
function Try-It([scriptblock]$b) { try { & $b } catch { "ERR " + $_.Exception.GetType().Name + ": " + $_.Exception.Message.Split("`n")[0].Trim() } }
$r = "$Drive\names"
foreach ($n in 'link-to-target', 'target.txt', 'hl-a', 'hl-b', 'xattr.txt') {
    Try-It { $i = Get-Item -LiteralPath "$r\$n" -Force; "{0,-16} attrs={1} len={2} LinkType={3} Target={4}" -f $n, $i.Attributes, $i.Length, $i.LinkType, ($i.Target -join ',') }
}
"read link-to-target: " + (Try-It { [System.IO.File]::ReadAllText("$r\link-to-target").Trim() })
"read target.txt    : " + (Try-It { [System.IO.File]::ReadAllText("$r\target.txt").Trim() })
"read hl-a / hl-b   : " + (Try-It { [System.IO.File]::ReadAllText("$r\hl-a").Trim() }) + " / " + (Try-It { [System.IO.File]::ReadAllText("$r\hl-b").Trim() })
"write via hl-a, read hl-b: " + (Try-It { [System.IO.File]::WriteAllText("$r\hl-a", "changed through a"); [System.IO.File]::ReadAllText("$r\hl-b") })
"streams of xattr.txt: " + (Try-It { (Get-Item -LiteralPath "$r\xattr.txt" -Stream * | ForEach-Object { $_.Stream + ':' + $_.Length }) -join ', ' })
"read stream user.k  : " + (Try-It { Get-Content -LiteralPath "$r\xattr.txt" -Stream user.k })
"cmd dir /a of names (first 12 lines):"
cmd /c "dir /a $r 2>&1" | Select-Object -First 12
"cmd dir /r xattr.txt:"
cmd /c "dir /r $r\xattr.txt 2>&1" | Select-Object -First 8
