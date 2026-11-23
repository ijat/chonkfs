<# Prints True or False: does the drive root exist. Run only through bounded.ps1. #>
param([Parameter(Mandatory)][string]$Drive)
Test-Path ($Drive.TrimEnd('\') + '\')
