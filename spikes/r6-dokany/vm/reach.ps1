<#
 W-N1 driver (step 3): serves a fresh copy of names.chonk with the layer's serve binary, reads MaximumComponentLength
 back, runs reachprobe.ps1 bounded, stops serve through its event. Run `preflight.ps1 -Letters X` first (D12).
   reach.ps1 -Layer winfsp|dokany -Mapping v1|v2 [-Extra '--name-cap 85'] [-Mount X:]
#>
param(
    [Parameter(Mandatory)][ValidateSet('winfsp','dokany')][string]$Layer,
    [Parameter(Mandatory)][ValidateSet('v1','v2')][string]$Mapping,
    [string]$Extra = '',
    [string]$Mount = 'X:'
)
. (Join-Path $PSScriptRoot 'lib.ps1')
Use-Layer $Layer $Mapping
$MP = $Mount.TrimEnd('\')
$cap = if ($Extra -match '--name-cap\s+(\d+)') { "cap$($Matches[1])" } elseif ($Mapping -eq 'v2') { 'cap255' } else { 'v1' }
$cfg = "$Layer-$Mapping-$cap"
$name = "reach-$cfg"
Say "=== reach $cfg at $([DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ'))"
$code = 0
try {
    if (-not (Start-Serve $name 'names.chonk' $MP $Extra)) { Say "WN1 RESULT $cfg serve-did-not-start"; Stop-All; exit 3 }
    if (-not (Test-VolumeCap $MP $Extra)) { Say "WN1 RESULT $cfg CAP-READBACK-MISMATCH"; $code = 6 }
    else {
        $v = BndPs "$name-probe" 180 'reachprobe.ps1' "-Drive $MP -Cfg $cfg"
        if ($v -like 'STUCK*') { Say "STUCK in the reach probe ($v): stop and report (D7)"; $code = 4 }
    }
} finally {
    Stop-All
    $gone = Wait-Gone $MP
    Show-Err $name 8
    Say "WN1 RESULT $cfg mount gone=$gone image=$(Join-Path $RUN "$name.chonk")"
}
exit $code
