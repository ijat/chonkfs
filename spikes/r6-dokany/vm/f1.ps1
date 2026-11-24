<# F1: does an application FlushFileBuffers reach the core as a commit? -Drive X: -Image <the serve image path>. #>
param([Parameter(Mandatory)][string]$Drive, [Parameter(Mandatory)][string]$Image)
function Img { $i = New-Object System.IO.FileInfo $Image; $i.Refresh(); '{0} bytes, last write {1:o}' -f $i.Length, $i.LastWriteTimeUtc }
$fs = [System.IO.File]::Open("$Drive\f1.bin", 'Create', 'ReadWrite', 'None')
$buf = New-Object byte[] 65536
(New-Object System.Random 7).NextBytes($buf)
$fs.Write($buf, 0, $buf.Length)
"after write, before flush : " + (Img)
$sw = [Diagnostics.Stopwatch]::StartNew()
$fs.Flush($true)   # FlushFileBuffers
$sw.Stop()
"after Flush(true)         : " + (Img) + (" ; Flush(true) took {0:N1} ms" -f $sw.Elapsed.TotalMilliseconds)
Start-Sleep -Milliseconds 100
"100 ms later               : " + (Img)
$fs.Dispose()
