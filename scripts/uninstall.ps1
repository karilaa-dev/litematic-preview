[CmdletBinding()]
param([switch]$Force)
$ErrorActionPreference = 'Stop'
# Only the installation this folder registered is removed unless -Force is given.
& (Join-Path $PSScriptRoot 'registration.ps1') -Mode Uninstall -Dll (Join-Path $PSScriptRoot '..\litematic_shell.dll') -Force:$Force
