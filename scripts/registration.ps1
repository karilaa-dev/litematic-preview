[CmdletBinding()]
param([Parameter(Mandatory)][ValidateSet('Install','Uninstall')]$Mode, [string]$Dll, [switch]$Replace, [switch]$Force)
$ErrorActionPreference = 'Stop'
if (-not [Environment]::Is64BitProcess) { throw 'Run 64-bit PowerShell.' }

$thumb = '{42F71B69-0D5E-48DE-95A4-35EAF6068401}'
$preview = '{42F71B69-0D5E-48DE-95A4-35EAF6068402}'
$classes = 'Software\Classes'
$localData = [Environment]::GetFolderPath('LocalApplicationData', 'Create')
if (-not $localData) { $localData = $env:LOCALAPPDATA }
if (-not $localData -or -not [IO.Path]::IsPathRooted($localData)) {
    throw 'Windows did not supply a LocalAppData path for the current user profile.'
}
$stateDir = Join-Path $localData 'LitematicPreview'
$journal = Join-Path $stateDir 'registration-v1.json'
$hive = [Microsoft.Win32.Registry]::CurrentUser

function Entry($Path,$Name,$Value) {
    [pscustomobject]@{ Path=$Path; Name=$Name; Value=$Value }
}

# Journals written before .schem support omit Extensions and cover only .litematic.
$extensions = @('.litematic','.schem')

function Plan($Library, $Extensions) {
    foreach ($class in @($thumb,$preview)) {
        $key = "$classes\CLSID\$class"
        Entry "$key\InprocServer32" '' $Library
        Entry "$key\InprocServer32" 'ThreadingModel' 'Apartment'
    }
    Entry "$classes\CLSID\$preview" 'AppID' '{6d2b5079-2f0b-48dd-ab7f-97cec514d30b}'
    Entry 'Software\Microsoft\Windows\CurrentVersion\PreviewHandlers' $preview 'Litematic Preview'
    foreach ($ext in @($Extensions | ForEach-Object { $_; "SystemFileAssociations\$_" })) {
        Entry "$classes\$ext\shellex\{e357fccd-a995-4576-b01f-234630154e96}" '' $thumb
        Entry "$classes\$ext\shellex\{8895b1c6-b41f-4c1c-a562-0d564250836f}" '' $preview
    }
}

function Snapshot($Entries) {
    $prior = @()
    $missing = [Collections.Generic.HashSet[string]]::new()
    foreach ($entry in $Entries) {
        $path = $entry.Path
        while ($path) {
            $k = $hive.OpenSubKey($path)
            if ($k) { $k.Dispose(); break }
            [void]$missing.Add($path)
            $i = $path.LastIndexOf('\')
            if ($i -lt 0) { break }
            $path = $path.Substring(0,$i)
        }
        $k = $hive.OpenSubKey($entry.Path)
        try {
            $exists = $k -and ($k.GetValueNames() -contains $entry.Name)
            $value = $null
            $kind = 'String'
            if ($exists) {
                $kind = $k.GetValueKind($entry.Name).ToString()
                if ($kind -notin 'String','ExpandString') { throw "Unexpected registry type in $($entry.Path)" }
                $value = $k.GetValue($entry.Name,$null,'DoNotExpandEnvironmentNames')
            }
            $prior += [pscustomobject]@{ Exists=[bool]$exists; Value=$value; Kind=$kind }
        } finally { if ($k) { $k.Dispose() } }
    }
    [pscustomobject]@{ Library=$Dll; Extensions=$extensions; Prior=$prior; Missing=@($missing) }
}

function Restore($State) {
    $planned = if ($State.Extensions) { @($State.Extensions) } else { @('.litematic') }
    $entries = @(Plan $State.Library $planned)
    if ($entries.Count -ne $State.Prior.Count) { throw 'Invalid registration journal.' }
    for ($i=$entries.Count-1; $i -ge 0; $i--) {
        $e=$entries[$i]; $p=$State.Prior[$i]
        $key=$hive.OpenSubKey($e.Path,$true)
        if (-not $key) { continue }
        try {
            if (($key.GetValueNames() -contains $e.Name) -and $key.GetValueKind($e.Name) -eq 'String' -and $key.GetValue($e.Name) -ceq $e.Value) {
                if ($p.Exists) { $key.SetValue($e.Name,$p.Value,[Microsoft.Win32.RegistryValueKind]$p.Kind) }
                else { $key.DeleteValue($e.Name,$false) }
            }
        } finally { $key.Dispose() }
    }
    foreach ($path in @($State.Missing | Sort-Object Length -Descending)) {
        if (-not ($entries | Where-Object { $_.Path -eq $path -or $_.Path.StartsWith("$path\") })) { continue }
        $k = $hive.OpenSubKey($path)
        if (-not $k) { continue }
        try { $empty = $k.ValueCount -eq 0 -and $k.SubKeyCount -eq 0 } finally { $k.Dispose() }
        if ($empty) { $hive.DeleteSubKey($path,$false) }
    }
    Remove-Item -LiteralPath $journal
    if ((Test-Path -LiteralPath $stateDir) -and @(Get-ChildItem -LiteralPath $stateDir -Force).Count -eq 0) {
        try { Remove-Item -LiteralPath $stateDir } catch {}
    }
}

# The journal is UTF-8 without a BOM, matching the MSI helper.
$utf8 = [Text.UTF8Encoding]::new($false)

function Read-Journal {
    [IO.File]::ReadAllText($journal, $utf8) | ConvertFrom-Json
}

# Mirrors paths_match_ignore_case in crates/msi-helper/src/reg.rs.
function Test-SamePath([string]$A, [string]$B) {
    $norm = {
        param([string]$Path)
        $p = $Path.Trim().Trim('"')
        if ($p.StartsWith('\\?\')) { $p = $p.Substring(4) }
        $p = $p.Replace('/','\')
        try { [IO.Path]::GetFullPath($p) } catch { $p }
    }
    (& $norm $A) -ieq (& $norm $B)
}

function Test-VcRuntimeX64([string]$DllPath) {
    $dllDir = [IO.Path]::GetDirectoryName($DllPath)
    if ($dllDir -and (Test-Path -LiteralPath (Join-Path $dllDir 'vcruntime140.dll'))) {
        return $true
    }
    return (Test-Path -LiteralPath (Join-Path ([Environment]::SystemDirectory) 'vcruntime140.dll'))
}

$mutex = [Threading.Mutex]::new($false, 'Local\LitematicPreviewRegistration')
try {
    try { $locked = $mutex.WaitOne(0) } catch [Threading.AbandonedMutexException] { $locked = $true }
    if (-not $locked) { throw 'Another registration operation is running.' }
    if ($Mode -eq 'Uninstall') {
        if (Test-Path -LiteralPath $journal) {
            $state = Read-Journal
            # A portable copy elsewhere must not remove the active installation.
            if ($Dll -and -not $Force -and -not (Test-SamePath $state.Library $Dll)) {
                Write-Warning "The active registration belongs to $($state.Library); leaving it intact. Run uninstall.ps1 -Force to remove it anyway."
            } else {
                Restore $state
            }
        }
    } else {
        $Dll = (Get-Item -LiteralPath $Dll).FullName
        if ([IO.Path]::GetFileName($Dll) -ine 'litematic_shell.dll') { throw 'Expected litematic_shell.dll.' }
        if (-not (Test-VcRuntimeX64 $Dll)) {
            throw 'Litematic Preview requires the Microsoft Visual C++ Redistributable (x64). Install it from https://aka.ms/vc14/vc_redist.x64.exe, then run this installer again.'
        }
        # The MSI replaces an earlier ZIP installation instead of failing on it.
        if ($Replace -and (Test-Path -LiteralPath $journal)) { Restore (Read-Journal) }
        if (Test-Path -LiteralPath $journal) { throw 'An installation journal exists. Run uninstall.ps1 before replacing this build.' }
        $entries = @(Plan $Dll $extensions)
        $state = Snapshot $entries
        [void][IO.Directory]::CreateDirectory($stateDir)
        # Journal publication precedes the first registry write, allowing recovery
        # with uninstall.ps1 even after a terminated install process.
        $temp = Join-Path $stateDir ('registration-' + [Guid]::NewGuid() + '.tmp')
        try {
            [IO.File]::WriteAllText($temp,($state | ConvertTo-Json -Depth 6),$utf8)
            [IO.File]::Move($temp,$journal)
        } finally { if (Test-Path -LiteralPath $temp) { Remove-Item -LiteralPath $temp } }
        try {
            foreach ($e in $entries) {
                $k=$hive.CreateSubKey($e.Path)
                try { $k.SetValue($e.Name,$e.Value,[Microsoft.Win32.RegistryValueKind]::String) }
                finally { $k.Dispose() }
            }
        } catch { Restore $state; throw }
    }
    if (-not ('LitematicPreview.ShellChange' -as [type])) {
        Add-Type -Namespace LitematicPreview -Name ShellChange -MemberDefinition @'
[System.Runtime.InteropServices.DllImport("shell32.dll")]
public static extern void SHChangeNotify(int eventId, uint flags, System.IntPtr item1, System.IntPtr item2);
'@
    }
    [LitematicPreview.ShellChange]::SHChangeNotify(0x08000000,0,[IntPtr]::Zero,[IntPtr]::Zero)
} finally {
    if ($locked) { $mutex.ReleaseMutex() }
    $mutex.Dispose()
}
