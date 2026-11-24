<#
 Prints the volume information Win32 gives for a drive: `VOLINFO root=<X:\> maxcomp=<n> flags=0x<hex> fs=<name>`
 (GetVolumeInformationW; maxcomp is MaximumComponentLength). Exit 1 when the call fails. Run only through bounded.ps1.
   volinfo.ps1 -Drive X:
#>
param([Parameter(Mandatory)][string]$Drive)
Add-Type -Namespace R6 -Name Vol -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("kernel32.dll", CharSet = System.Runtime.InteropServices.CharSet.Unicode, SetLastError = true)]
public static extern bool GetVolumeInformationW(string root, System.Text.StringBuilder label, uint labelLen, out uint serial,
    out uint maxComp, out uint flags, System.Text.StringBuilder fsName, uint fsLen);
'@
$root = $Drive.TrimEnd('\') + '\'
$label = New-Object System.Text.StringBuilder 261
$fs = New-Object System.Text.StringBuilder 261
[uint32]$serial = 0; [uint32]$max = 0; [uint32]$flags = 0
if (-not [R6.Vol]::GetVolumeInformationW($root, $label, 261, [ref]$serial, [ref]$max, [ref]$flags, $fs, 261)) {
    "VOLINFO root=$root FAILED win32=$([Runtime.InteropServices.Marshal]::GetLastWin32Error())"
    exit 1
}
"VOLINFO root=$root maxcomp=$max flags=0x$($flags.ToString('X')) fs=$fs label=$label"
