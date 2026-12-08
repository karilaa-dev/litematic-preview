[CmdletBinding()]
param([string]$Dll = (Join-Path $PSScriptRoot '..\litematic_shell.dll'))
$ErrorActionPreference = 'Stop'
& (Join-Path $PSScriptRoot 'registration.ps1') -Mode Install -Dll $Dll
