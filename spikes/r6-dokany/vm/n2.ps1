<# N2: case behaviour. -Mode ci (plain.chonk) or cs (cs.chonk). Run only bounded. #>
param([Parameter(Mandatory)][string]$Drive, [Parameter(Mandatory)][ValidateSet('ci', 'cs')][string]$Mode)
$ErrorActionPreference = 'Continue'
function Try-It([scriptblock]$b) { try { & $b } catch { "ERR " + $_.Exception.GetType().Name + ": " + $_.Exception.Message.Split("`n")[0].Trim() } }
function Leafs([string]$dir) { Try-It { ([System.IO.Directory]::GetFileSystemEntries($dir) | ForEach-Object { [System.IO.Path]::GetFileName($_) }) -join ',' } }
$d = "$Drive\"
if ($Mode -eq 'ci') {
    Try-It { [System.IO.File]::WriteAllText("${d}Foo", 'one'); 'create Foo: ok' }
    "open FOO: " + (Try-It { [System.IO.File]::ReadAllText("${d}FOO") })
    "File.Exists(fOo): " + (Try-It { [System.IO.File]::Exists("${d}fOo") })
    "listing: " + (Leafs $d)
    "create FOO again (overwrite semantics): " + (Try-It { [System.IO.File]::WriteAllText("${d}FOO", 'two'); 'ok' })
    "listing after: " + (Leafs $d) + " content(Foo)=" + (Try-It { [System.IO.File]::ReadAllText("${d}Foo") })
    "delete as FOO: " + (Try-It { [System.IO.File]::Delete("${d}FOO"); 'ok' }) + "; listing: " + (Leafs $d)
    Try-It { [System.IO.File]::WriteAllText("${d}foo", 'low'); 'create foo: ok' }
    "case-only rename foo -> Foo (File.Move): " + (Try-It { [System.IO.File]::Move("${d}foo", "${d}Foo"); 'ok' }) + "; listing: " + (Leafs $d)
    "case-only rename Foo -> fOO (cmd ren): " + (cmd /c "ren ${d}Foo fOO 2>&1") + "; listing: " + (Leafs $d)
    $nfc = [string][char]0x00E9; $nfd = 'e' + [char]0x0301
    Try-It { [System.IO.File]::WriteAllText("${d}c-$nfc.txt", 'nfc'); 'create NFC: ok' }
    "open NFD spelling: " + (Try-It { [System.IO.File]::ReadAllText("${d}c-$nfd.txt") })
    "listing (codepoints of the e-acute name): " + (Try-It { ([System.IO.Directory]::GetFileSystemEntries($d) | Where-Object { $_ -like '*c-*' } | ForEach-Object { ([System.IO.Path]::GetFileName($_).ToCharArray() | ForEach-Object { '{0:X4}' -f [int]$_ }) -join ' ' }) })
    Try-It { [System.IO.File]::WriteAllText("${d}d-$nfd.txt", 'nfd'); 'create NFD: ok' }
    "open NFC spelling: " + (Try-It { [System.IO.File]::ReadAllText("${d}d-$nfc.txt") })
    "create NFC spelling of the NFD file (same file or new?): " + (Try-It { [System.IO.File]::WriteAllText("${d}d-$nfc.txt", 'again'); 'ok' }) + "; listing: " + (Leafs $d | ForEach-Object { $_ })
} else {
    Try-It { [System.IO.File]::WriteAllText("${d}a", 'lower'); [System.IO.File]::WriteAllText("${d}A", 'UPPER'); 'create a and A: ok' }
    "listing: " + (Leafs $d)
    "read a: " + (Try-It { [System.IO.File]::ReadAllText("${d}a") }) + "; read A: " + (Try-It { [System.IO.File]::ReadAllText("${d}A") })
    "Exists(a)=" + (Try-It { [System.IO.File]::Exists("${d}a") }) + " Exists(A)=" + (Try-It { [System.IO.File]::Exists("${d}A") }) + " Exists(b)=" + (Try-It { [System.IO.File]::Exists("${d}b") })
    "cmd dir:"; cmd /c "dir /b $d 2>&1"
    "PowerShell Get-ChildItem:"; Try-It { Get-ChildItem $d | ForEach-Object { '  ' + $_.Name + ' ' + $_.Length } }
    "Get-Content a / A: " + (Try-It { Get-Content "${d}a" }) + " / " + (Try-It { Get-Content "${d}A" })
    "delete A: " + (Try-It { [System.IO.File]::Delete("${d}A"); 'ok' }) + "; listing: " + (Leafs $d)
}
