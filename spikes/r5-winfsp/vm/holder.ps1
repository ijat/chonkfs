<# E2 helper: opens a file on a mount, writes, then waits for a go-file and tries more I/O. Output is the raw answer. #>
param([Parameter(Mandatory)][string]$Path, [Parameter(Mandatory)][string]$Go, [int]$WaitSec = 40)
$ErrorActionPreference = 'Continue'
function Try-It([string]$label, [scriptblock]$b) {
    $t = Get-Date
    try { $r = & $b; "$label : ok $r (" + [int]((Get-Date) - $t).TotalMilliseconds + " ms)" }
    catch { "$label : ERR " + $_.Exception.GetType().Name + " hresult=0x{0:X8} " -f $_.Exception.HResult + $_.Exception.Message.Split("`n")[0].Trim() + " (" + [int]((Get-Date) - $t).TotalMilliseconds + " ms)" }
}
$fs = [System.IO.File]::Open($Path, 'OpenOrCreate', 'ReadWrite', 'ReadWrite')
$buf = New-Object byte[] 4096
$fs.Write($buf, 0, $buf.Length)
"HOLDING $Path"
[Console]::Out.Flush()
for ($i = 0; $i -lt ($WaitSec * 10) -and -not (Test-Path $Go); $i++) { Start-Sleep -Milliseconds 100 }
"GO"
Try-It 'write 4096 more' { $fs.Write($buf, 0, $buf.Length); 'done' }
Try-It 'flush(true)' { $fs.Flush($true); 'done' }
Try-It 'seek+read' { $null = $fs.Seek(0, 'Begin'); $fs.Read($buf, 0, $buf.Length) }
Try-It 'length' { $fs.Length }
Try-It 'close' { $fs.Dispose(); 'done' }
