# Runs only on the disposable Windows CI VM. Elevated COM clients can ignore
# per-user COM registrations. Use an ordinary local user for Shell activation.
[CmdletBinding()]
param(
    [string]$SmokeExe = 'target/debug/examples/registered-smoke.exe'
)
$ErrorActionPreference = 'Stop'
$stage = Join-Path $env:PUBLIC ('litematic-test-' + [guid]::NewGuid().ToString('N'))
$name = 'LpSmoke' + [guid]::NewGuid().ToString('N').Substring(0,8)
$secret = ConvertTo-SecureString ('Lp1!' + [guid]::NewGuid().ToString('N')) -AsPlainText -Force
$user = $null
try {
    [void](New-Item -ItemType Directory $stage)
    Copy-Item dist -Destination $stage -Recurse
    Copy-Item $SmokeExe,fixtures/small.litematic,fixtures/castle-sponge.schem -Destination $stage
    $script = Join-Path $stage 'exercise.ps1'
    @'
$ErrorActionPreference = 'Stop'
Set-Location -LiteralPath $PSScriptRoot
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
Write-Output $identity.Name
# Start-Process loads HKCU with the supplied credential but can inherit the
# runner's environment. Expand HKCU's known folders against this user's profile.
$profileKey = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\' + $identity.User.Value
$env:USERPROFILE = (Get-ItemProperty -LiteralPath $profileKey -Name ProfileImagePath).ProfileImagePath
# This secondary logon has no Explorer first-run setup. Provision its own
# profile directories before invoking the packaged installer and the Shell.
$env:LOCALAPPDATA = Join-Path $env:USERPROFILE 'AppData\Local'
$env:APPDATA = Join-Path $env:USERPROFILE 'AppData\Roaming'
$env:TEMP = $env:TMP = Join-Path $env:LOCALAPPDATA 'Temp'
foreach ($dir in @($env:TEMP,$env:APPDATA,(Join-Path $env:USERPROFILE 'AppData\LocalLow'))) {
    [void][IO.Directory]::CreateDirectory($dir)
}
Write-Output "Test profile: $env:USERPROFILE, local app data: $env:LOCALAPPDATA"
whoami.exe /groups | Select-String 'S-1-16-'
if (([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Shell test requires an ordinary user token'
}
.\dist\scripts\install.ps1
try {
    foreach ($fixture in '.\small.litematic','.\castle-sponge.schem') {
        .\registered-smoke.exe $fixture
        if ($LASTEXITCODE) { throw "Registered smoke returned $LASTEXITCODE for $fixture" }
    }
} finally {
    .\dist\scripts\uninstall.ps1
}
'@ | Set-Content -LiteralPath $script -Encoding utf8
    $user = New-LocalUser -Name $name -Password $secret
    $credential = [pscredential]::new("$env:COMPUTERNAME\$name",$secret)
    $stdout = Join-Path $env:RUNNER_TEMP 'registered-shell-out.txt'
    $stderr = Join-Path $env:RUNNER_TEMP 'registered-shell-err.txt'
    $proc = Start-Process "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe" -LoadUserProfile -Credential $credential -WorkingDirectory $stage -PassThru -Wait -RedirectStandardOutput $stdout -RedirectStandardError $stderr -ArgumentList '-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-File',"`"$script`""
    Get-Content $stdout,$stderr
    if ($proc.ExitCode -ne 0) { throw "Standard-user test exited with $($proc.ExitCode)" }
} finally {
    if ($user) { Remove-LocalUser -SID $user.SID }
    if (Test-Path -LiteralPath $stage) {
        # Windows can keep the unregistered DLL mapped in the Shell surrogate.
        # The hosted VM owns the remaining lifetime of this unique staging dir.
        try { Remove-Item -LiteralPath $stage -Recurse -Force }
        catch [UnauthorizedAccessException], [IO.IOException] {
            Write-Warning "Staging cleanup deferred to runner disposal: $($_.Exception.Message)"
        }
    }
}
