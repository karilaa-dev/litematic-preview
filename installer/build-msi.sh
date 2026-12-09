#!/usr/bin/env bash
# Build a per-user Windows Installer package from a staged Windows x64 package
# directory (the contents of the litematic-preview-windows-x64-stage artifact).
#
#   installer/build-msi.sh STAGE_DIR OUTPUT.msi [VERSION]
#
# Requires wixl from msitools (Arch: msitools, Debian/Ubuntu: wixl). VERSION
# defaults to the workspace version; Windows Installer upgrades compare only
# its first three fields.
set -euo pipefail

if (($# < 2 || $# > 3)); then
    echo "usage: $0 STAGE_DIR OUTPUT.msi [VERSION]" >&2
    exit 1
fi

for tool in wixl msibuild; do
    command -v "$tool" >/dev/null 2>&1 || {
        echo "$tool not found (install msitools on Arch, or wixl and msitools on Debian/Ubuntu)" >&2
        exit 1
    }
done

here=$(cd "$(dirname "$0")" && pwd)
stage=$(cd "$1" && pwd)
out=$2
version=${3:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/../Cargo.toml" | head -1)}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(\.[0-9]+)?$ ]] || { echo "invalid version $version" >&2; exit 1; }

for f in litematic_shell.dll litematic-preview.exe README.md; do
    [[ -f $stage/$f ]] || { echo "missing $f in $stage" >&2; exit 1; }
done

helper_dll=""
for candidate in "$stage/installer/litematic_msi.dll" "$stage/litematic_msi.dll"; do
    if [[ -f $candidate ]]; then
        helper_dll=$candidate
        break
    fi
done
[[ -n $helper_dll ]] || {
    echo "missing litematic_msi.dll in $stage (expected installer/litematic_msi.dll or litematic_msi.dll)" >&2
    exit 1
}

xml() { sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' -e 's/"/\&quot;/g' <<<"$1"; }

# One component per file, each keyed by its own HKCU value, as per-user
# components in a profile directory require a registry key path. Each
# directory also gets a component that removes the folder once it is empty.
n=0
components() {
    local dir=$1 rel out=$work/$3.xml
    n=$((n + 1))
    cat >>"$out" <<EOF
          <Component Id="C$n" Guid="*">
            <RegistryValue Root="HKCU" Key="Software\\Litematic Preview\\Folders" Name="$(xml "$dir")" Type="integer" Value="1" KeyPath="yes"/>
            <RemoveFolder Id="RemoveFolder$n" On="uninstall"/>
          </Component>
EOF
    for path in "$stage/$dir"/*; do
        [[ -f $path ]] || continue
        rel=${path#"$stage/"}
        rel=${rel#./}
        # The native MSI custom-action DLL is embedded in the Binary table, not installed on disk.
        [[ $rel == litematic_msi.dll ]] && continue
        n=$((n + 1))
        local id="${2:-}F$n"
        [[ $rel == litematic_shell.dll ]] && id=ShellDll
        cat >>"$out" <<EOF
          <Component Id="C$n" Guid="*">
            <RegistryValue Root="HKCU" Key="Software\\Litematic Preview\\Files" Name="$(xml "$rel")" Type="integer" Value="1" KeyPath="yes"/>
            <File Id="$id" Name="$(xml "$(basename "$path")")" Source="$(xml "$path")"/>
          </Component>
EOF
    done
}

# wixl 0.106 reads the UI's License.rtf from the source file's directory.
work=$(mktemp -d)
trap '[[ -n ${KEEP_WXS:-} ]] || rm -rf "$work"' EXIT
cp "$here/notice.rtf" "$work/License.rtf"
# Copy the stock UI extension and substitute the dialog artwork and enhanced dialogs.
shopt -s nullglob
ext_dirs=(/usr/share/wixl-*/ext)
shopt -u nullglob
ext=""
if ((${#ext_dirs[@]} > 0)); then
    ext=$(printf '%s\n' "${ext_dirs[@]}" | sort -V | tail -1)
fi
[[ -d $ext/ui ]] || { echo "wixl UI extension not found (install msitools or wixl-data)" >&2; exit 1; }
cp -r "$ext" "$work/ext"
cp "$here/dialog.bmp" "$work/ext/ui/bitmaps/dlgbmp.bmp"
cp "$here/banner.bmp" "$work/ext/ui/bitmaps/bannrbmp.bmp"

# Enhance ProgressDlg with live ActionData detail output and ActionText descriptions
# for both standard Windows Installer stages and our native shell-registration actions.
cat >"$work/ext/ui/ProgressDlg.wxs" <<'EOF'
<!-- Derived from WixUI (wixl-data). Copyright (c) .NET Foundation and contributors. All rights reserved. Licensed under the Microsoft Reciprocal License. See installer/WixUI-LICENSE.txt for full license information. -->
<Wix xmlns="http://wixtoolset.org/schemas/v4/wxs">
    <Fragment>
        <UI>
            <Dialog Id="ProgressDlg" Width="370" Height="270" Title="[ProductName] Setup" Modeless="yes">
                <Control Id="Cancel" Type="PushButton" X="304" Y="243" Width="56" Height="17" Default="yes" Cancel="yes" Text="Cancel">
                    <Publish Event="SpawnDialog" Value="CancelDlg" />
                </Control>
                <Control Id="BannerBitmap" Type="Bitmap" X="0" Y="0" Width="370" Height="44" TabSkip="no" Text="WixUI_Bmp_Banner" />
                <Control Id="Back" Type="PushButton" X="180" Y="243" Width="56" Height="17" Disabled="yes" Text="Back" />
                <Control Id="Next" Type="PushButton" X="236" Y="243" Width="56" Height="17" Disabled="yes" Text="Next" />
                <Control Id="BannerLine" Type="Line" X="0" Y="44" Width="370" Height="0" />
                <Control Id="BottomLine" Type="Line" X="0" Y="234" Width="370" Height="0" />
                <Control Id="TextInstalling" Type="Text" X="20" Y="65" Width="330" Height="30" Hidden="yes" NoPrefix="yes" Text="Please wait while the Setup Wizard installs [ProductName]." ShowCondition="NOT Installed OR (Installed AND (RESUME OR Preselected) AND NOT PATCH)" />
                <Control Id="TitleInstalling" Type="Text" X="20" Y="15" Width="330" Height="15" Transparent="yes" NoPrefix="yes" Hidden="yes" Text="{\WixUI_Font_Title}Installing [ProductName]" ShowCondition="NOT Installed OR (Installed AND (RESUME OR Preselected) AND NOT PATCH)" />
                <Control Id="TextChanging" Type="Text" X="20" Y="65" Width="330" Height="30" Hidden="yes" NoPrefix="yes" Text="Please wait while the Setup Wizard changes [ProductName]." ShowCondition="WixUI_InstallMode = &quot;Change&quot;" />
                <Control Id="TitleChanging" Type="Text" X="20" Y="15" Width="330" Height="15" Transparent="yes" NoPrefix="yes" Hidden="yes" Text="{\WixUI_Font_Title}Changing [ProductName]" ShowCondition="WixUI_InstallMode = &quot;Change&quot;" />
                <Control Id="TextRepairing" Type="Text" X="20" Y="65" Width="330" Height="30" Hidden="yes" NoPrefix="yes" Text="Please wait while the Setup Wizard repairs [ProductName]." ShowCondition="WixUI_InstallMode = &quot;Repair&quot;" />
                <Control Id="TitleRepairing" Type="Text" X="20" Y="15" Width="330" Height="15" Transparent="yes" NoPrefix="yes" Hidden="yes" Text="{\WixUI_Font_Title}Repairing [ProductName]" ShowCondition="WixUI_InstallMode = &quot;Repair&quot;" />
                <Control Id="TextRemoving" Type="Text" X="20" Y="65" Width="330" Height="30" Hidden="yes" NoPrefix="yes" Text="Please wait while the Setup Wizard removes [ProductName]." ShowCondition="WixUI_InstallMode = &quot;Remove&quot;" />
                <Control Id="TitleRemoving" Type="Text" X="20" Y="15" Width="330" Height="15" Transparent="yes" NoPrefix="yes" Hidden="yes" Text="{\WixUI_Font_Title}Removing [ProductName]" ShowCondition="WixUI_InstallMode = &quot;Remove&quot;" />
                <Control Id="TextUpdating" Type="Text" X="20" Y="65" Width="330" Height="30" Hidden="yes" NoPrefix="yes" Text="Please wait while the Setup Wizard updates [ProductName]." ShowCondition="WixUI_InstallMode = &quot;Update&quot;" />
                <Control Id="TitleUpdating" Type="Text" X="20" Y="15" Width="330" Height="15" Transparent="yes" NoPrefix="yes" Hidden="yes" Text="{\WixUI_Font_Title}Updating [ProductName]" ShowCondition="WixUI_InstallMode = &quot;Update&quot;" />
                <Control Id="StatusLabel" Type="Text" X="20" Y="100" Width="40" Height="10" Text="Status:" />
                <Control Id="ActionText" Type="Text" X="62" Y="100" Width="288" Height="12" NoPrefix="yes">
                    <Subscribe Event="ActionText" Attribute="Text" />
                </Control>
                <Control Id="ProgressBar" Type="ProgressBar" X="20" Y="116" Width="330" Height="10" ProgressBlocks="yes" Text="Progress">
                    <Subscribe Event="SetProgress" Attribute="Progress" />
                </Control>
                <Control Id="ActionData" Type="Text" X="20" Y="134" Width="330" Height="42" NoPrefix="yes">
                    <Subscribe Event="ActionData" Attribute="Text" />
                </Control>
            </Dialog>

            <ProgressText Action="AppSearch" Template="Property: [1]">Checking system prerequisites</ProgressText>
            <ProgressText Action="FindRelatedProducts" Template="Found application: [1]">Searching for earlier versions</ProgressText>
            <ProgressText Action="LaunchConditions">Evaluating system requirements</ProgressText>
            <ProgressText Action="CostInitialize">Computing space requirements</ProgressText>
            <ProgressText Action="FileCost">Computing space requirements</ProgressText>
            <ProgressText Action="CostFinalize">Computing space requirements</ProgressText>
            <ProgressText Action="InstallValidate">Validating install</ProgressText>
            <ProgressText Action="RemoveExistingProducts" Template="Application: [1]">Removing earlier version</ProgressText>
            <ProgressText Action="ProcessComponents">Updating component registration</ProgressText>
            <ProgressText Action="RemoveRegistryValues" Template="Key: [1]">Removing installer metadata</ProgressText>
            <ProgressText Action="RollbackUnregisterShell" Template="[1]">Restoring Explorer shell handler registration</ProgressText>
            <ProgressText Action="UnregisterShell" Template="[1]">Unregistering Windows Explorer shell handlers</ProgressText>
            <ProgressText Action="RemoveFiles" Template="File: [1]">Removing files</ProgressText>
            <ProgressText Action="InstallFiles" Template="File: [1]">Copying new files</ProgressText>
            <ProgressText Action="RollbackRegisterShell" Template="[1]">Rolling back Explorer shell handler registration</ProgressText>
            <ProgressText Action="RegisterShell" Template="[1]">Registering Windows Explorer shell handlers</ProgressText>
            <ProgressText Action="WriteRegistryValues" Template="Key: [1]">Writing installer metadata</ProgressText>
            <ProgressText Action="RegisterUser">Registering user</ProgressText>
            <ProgressText Action="RegisterProduct">Registering product</ProgressText>
            <ProgressText Action="PublishFeatures">Publishing product features</ProgressText>
            <ProgressText Action="PublishProduct">Publishing product information</ProgressText>

            <InstallUISequence>
                <Show Dialog="ProgressDlg" Before="ExecuteAction" Overridable="yes" />
            </InstallUISequence>
        </UI>
    </Fragment>
</Wix>
EOF

# Enhance ExitDialog with a "View log..." button and an in-MSI scrollable InstallLogDlg.
cat >"$work/ext/ui/ExitDialog.wxs" <<'EOF'
<!-- Derived from WixUI (wixl-data). Copyright (c) .NET Foundation and contributors. All rights reserved. Licensed under the Microsoft Reciprocal License. See installer/WixUI-LICENSE.txt for full license information. -->
<Wix xmlns="http://wixtoolset.org/schemas/v4/wxs">
    <Fragment>
        <UI>
            <Dialog Id="ExitDialog" Width="370" Height="270" Title="[ProductName] Setup">
                <Control Id="Finish" Type="PushButton" X="236" Y="243" Width="56" Height="17" Default="yes" Cancel="yes" Text="Finish" />
                <Control Id="ViewLog" Type="PushButton" X="18" Y="243" Width="64" Height="17" Text="View log...">
                    <Publish Event="DoAction" Value="LoadInstallLog" Order="1" />
                    <Publish Event="SpawnDialog" Value="InstallLogDlg" Order="2" />
                </Control>
                <Control Id="Cancel" Type="PushButton" X="304" Y="243" Width="56" Height="17" Disabled="yes" Text="Cancel" />
                <Control Id="Bitmap" Type="Bitmap" X="0" Y="0" Width="370" Height="234" TabSkip="no" Text="WixUI_Bmp_Dialog" />
                <Control Id="Back" Type="PushButton" X="180" Y="243" Width="56" Height="17" Disabled="yes" Text="Back" />
                <Control Id="BottomLine" Type="Line" X="0" Y="234" Width="370" Height="0" />
                <Control Id="Description" Type="Text" X="135" Y="70" Width="220" Height="36" Transparent="yes" NoPrefix="yes" Text="Click the Finish button to exit the Setup Wizard." />
                <Control Id="Title" Type="Text" X="135" Y="20" Width="220" Height="50" Transparent="yes" NoPrefix="yes" Text="{\WixUI_Font_Bigger}Completed the [ProductName] Setup Wizard" />
                <Control Id="OptionalText" Type="Text" X="135" Y="110" Width="220" Height="80" Transparent="yes" NoPrefix="yes" Hidden="yes" Text="[WIXUI_EXITDIALOGOPTIONALTEXT]" ShowCondition="WIXUI_EXITDIALOGOPTIONALTEXT AND NOT Installed" />
                <Control Id="OptionalCheckBox" Type="CheckBox" X="135" Y="190" Width="220" Height="40" Hidden="yes" Property="WIXUI_EXITDIALOGOPTIONALCHECKBOX" CheckBoxValue="1" Text="[WIXUI_EXITDIALOGOPTIONALCHECKBOXTEXT]" ShowCondition="WIXUI_EXITDIALOGOPTIONALCHECKBOXTEXT AND NOT Installed" />
            </Dialog>

            <Dialog Id="InstallLogDlg" Width="370" Height="270" Title="[ProductName] Setup - Log">
                <Control Id="Close" Type="PushButton" X="304" Y="243" Width="56" Height="17" Default="yes" Cancel="yes" Text="Close">
                    <Publish Event="EndDialog" Value="Return" />
                </Control>
                <Control Id="LogList" Type="ListBox" X="20" Y="68" Width="330" Height="156" Property="INSTALL_LOG_LINE" Sunken="yes" />
                <Control Id="BannerBitmap" Type="Bitmap" X="0" Y="0" Width="370" Height="44" TabSkip="no" Text="WixUI_Bmp_Banner" />
                <Control Id="Title" Type="Text" X="20" Y="15" Width="330" Height="15" Transparent="yes" NoPrefix="yes" Text="{\WixUI_Font_Title}[ProductName] Setup Log" />
                <Control Id="BannerLine" Type="Line" X="0" Y="44" Width="370" Height="0" />
                <Control Id="Subtitle" Type="Text" X="20" Y="52" Width="330" Height="12" NoPrefix="yes" Text="Actions performed during setup:" />
                <Control Id="BottomLine" Type="Line" X="0" Y="234" Width="370" Height="0" />
            </Dialog>

            <InstallUISequence>
                <Show Dialog="ExitDialog" OnExit="success" Overridable="yes" />
            </InstallUISequence>

            <AdminUISequence>
                <Show Dialog="ExitDialog" OnExit="success" Overridable="yes" />
            </AdminUISequence>
        </UI>
    </Fragment>
</Wix>
EOF

# Setup step shown before the license when the Visual C++ runtime is missing,
# in place of a launch-condition message box. Next looks again (DetectVcRuntime)
# and moves on once the runtime is found; publishing VCRUNTIME_CHECKED afterwards
# makes Windows Installer re-evaluate the status text's ShowCondition.
cat >"$work/ext/ui/VcRuntimeDlg.wxs" <<'EOF'
<!-- Derived from WixUI (wixl-data). Copyright (c) .NET Foundation and contributors. All rights reserved. Licensed under the Microsoft Reciprocal License. See installer/WixUI-LICENSE.txt for full license information. -->
<Wix xmlns="http://wixtoolset.org/schemas/v4/wxs">
    <Fragment>
        <UI>
            <Dialog Id="VcRuntimeDlg" Width="370" Height="270" Title="[ProductName] Setup">
                <Control Id="Next" Type="PushButton" X="236" Y="243" Width="56" Height="17" Default="yes" Text="Next">
                    <Publish Event="DoAction" Value="DetectVcRuntime" Order="1" />
                    <Publish Property="VCRUNTIME_CHECKED" Value="1" Order="2" />
                    <Publish Event="EndDialog" Value="Return" Order="3" Condition="VCRUNTIME_X64_INSTALLED = &quot;#1&quot; OR VCRUNTIME_WOW64_INSTALLED = &quot;#1&quot;" />
                </Control>
                <Control Id="Back" Type="PushButton" X="180" Y="243" Width="56" Height="17" Disabled="yes" Text="Back" />
                <Control Id="Cancel" Type="PushButton" X="304" Y="243" Width="56" Height="17" Cancel="yes" Text="Cancel">
                    <Publish Event="SpawnDialog" Value="CancelDlg" />
                </Control>
                <Control Id="BannerBitmap" Type="Bitmap" X="0" Y="0" Width="370" Height="44" TabSkip="no" Text="WixUI_Bmp_Banner" />
                <Control Id="Title" Type="Text" X="20" Y="9" Width="290" Height="15" Transparent="yes" NoPrefix="yes" Text="{\WixUI_Font_Title}Install the Microsoft Visual C++ Redistributable" />
                <Control Id="Description" Type="Text" X="20" Y="25" Width="290" Height="15" Transparent="yes" NoPrefix="yes" Text="[ProductName] needs this free Microsoft component to show previews." />
                <Control Id="BannerLine" Type="Line" X="0" Y="44" Width="370" Height="0" />
                <Control Id="Intro" Type="Text" X="20" Y="56" Width="330" Height="20" NoPrefix="yes" Text="It isn't installed on this PC yet. It takes about a minute:" />
                <Control Id="Step1" Type="Text" X="20" Y="80" Width="330" Height="12" NoPrefix="yes" Text="1.  Download and run the installer from Microsoft:" />
                <Control Id="DownloadLink" Type="Hyperlink" X="34" Y="95" Width="316" Height="12" Text="&lt;a href=&quot;https://aka.ms/vc14/vc_redist.x64.exe&quot;&gt;Download Visual C++ Redistributable (x64)&lt;/a&gt;" />
                <Control Id="Step2" Type="Text" X="20" Y="114" Width="330" Height="20" NoPrefix="yes" Text="2.  When it finishes, come back here and click Next. Setup checks again and continues." />
                <Control Id="NotFound" Type="Text" X="20" Y="144" Width="330" Height="24" NoPrefix="yes" Hidden="yes" Text="{\WixUI_Font_Title}Setup still can't find it. Make sure the Microsoft installer has finished, then click Next again." ShowCondition="VCRUNTIME_CHECKED = &quot;1&quot;" />
                <Control Id="PageLink" Type="Hyperlink" X="20" Y="214" Width="330" Height="12" Text="Other versions and details: &lt;a href=&quot;https://learn.microsoft.com/cpp/windows/latest-supported-vc-redist&quot;&gt;Microsoft's Visual C++ download page&lt;/a&gt;" />
                <Control Id="BottomLine" Type="Line" X="0" Y="234" Width="370" Height="0" />
            </Dialog>

            <InstallUISequence>
                <Show Dialog="VcRuntimeDlg" Sequence="1294" Condition="NOT Installed AND NOT (VCRUNTIME_X64_INSTALLED = &quot;#1&quot; OR VCRUNTIME_WOW64_INSTALLED = &quot;#1&quot;)" />
            </InstallUISequence>
        </UI>
    </Fragment>
</Wix>
EOF

# wixl loads extension files only when something references them by Id, so the
# product references this UI, which pulls in the stock wizard and our extra step.
cat >"$work/ext/ui/LitematicUI.wxs" <<'EOF'
<Wix xmlns="http://wixtoolset.org/schemas/v4/wxs">
    <Fragment>
        <UI Id="LitematicUI">
            <DialogRef Id="VcRuntimeDlg" />
        </UI>
        <UIRef Id="WixUI_Minimal" />
    </Fragment>
</Wix>
EOF

wxs=$work/litematic-preview.wxs
components . "" root
[[ -d $stage/third-party-notices ]] && components third-party-notices N notices
cat >"$wxs" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<Wix xmlns="http://schemas.microsoft.com/wix/2006/wi">
  <Product Id="*" Name="Litematic Preview" Language="1033" Version="$version"
           Manufacturer="Litematic Preview" UpgradeCode="4721EB5E-DBF9-4C9C-B866-AB0053539461">
    <Package InstallerVersion="500" Compressed="yes" InstallScope="perUser"
             Description="Explorer thumbnails and 3D previews for Minecraft schematics"
             Comments="Registers .litematic and .schem thumbnail and preview handlers for the current user."/>
    <Media Id="1" Cabinet="files.cab" EmbedCab="yes"/>
    <MajorUpgrade DowngradeErrorMessage="A newer version of Litematic Preview is already installed."/>

    <!-- Require the x64 Visual C++ v14 runtime before installing or upgrading,
         while always allowing uninstall/maintenance of an existing install.
         With the full wizard, VcRuntimeDlg handles a missing runtime as a setup
         step, so the client-side check is deferred to it through a private
         property; the execute sequence never sees that property and still
         enforces the condition, which covers silent and basic-UI installs. -->
    <Property Id="VCRUNTIME_X64_INSTALLED">
      <RegistrySearch Id="VcRuntimeX64" Root="HKLM" Key="SOFTWARE\\Microsoft\\VisualStudio\\14.0\\VC\\Runtimes\\x64" Name="Installed" Type="raw" Win64="yes"/>
    </Property>
    <Property Id="VCRUNTIME_WOW64_INSTALLED">
      <RegistrySearch Id="VcRuntimeWow64" Root="HKLM" Key="SOFTWARE\\Microsoft\\VisualStudio\\14.0\\VC\\Runtimes\\x64" Name="Installed" Type="raw" Win64="no"/>
    </Property>
    <Condition Message="Litematic Preview requires the Microsoft Visual C++ Redistributable (x64). Install it from https://aka.ms/vc14/vc_redist.x64.exe, then run this installer again.">Installed OR VcRuntimeCheckInWizard OR VCRUNTIME_X64_INSTALLED = "#1" OR VCRUNTIME_WOW64_INSTALLED = "#1"</Condition>
    <CustomAction Id="DeferVcRuntimeCheckToWizard" Property="VcRuntimeCheckInWizard" Value="1"/>
    <CustomAction Id="DetectVcRuntime" BinaryKey="MsiHelperDll" DllEntry="DetectVcRuntime" Execute="immediate" Return="ignore"/>
    <InstallUISequence>
      <Custom Action="DeferVcRuntimeCheckToWizard" Before="LaunchConditions">UILevel = 5</Custom>
    </InstallUISequence>

    <Icon Id="ProductIcon" SourceFile="$(xml "$here/litematic-preview.ico")"/>
    <Property Id="ARPPRODUCTICON" Value="ProductIcon"/>
    <Property Id="ARPNOREPAIR" Value="1"/>
    <Property Id="ARPCOMMENTS" Value="Explorer thumbnails and interactive 3D previews for .litematic and .schem files"/>
    <Property Id="ARPURLINFOABOUT" Value="https://github.com/karilaa-dev/litematic-preview"/>
    <Property Id="WIXUI_EXITDIALOGOPTIONALTEXT" Value="Explorer thumbnails and the 3D Preview pane (Alt+P) are ready for .litematic and .schem files."/>

    <Directory Id="TARGETDIR" Name="SourceDir">
      <Directory Id="LocalAppDataFolder">
        <Directory Id="ProgramsDir" Name="Programs">
          <Directory Id="INSTALLDIR" Name="Litematic Preview">
$(cat "$work/root.xml")
$( [[ -d $stage/third-party-notices ]] && { echo '            <Directory Id="NoticesDir" Name="third-party-notices">'; cat "$work/notices.xml"; echo '            </Directory>'; } )
          </Directory>
        </Directory>
      </Directory>
    </Directory>

    <Feature Id="Main" Title="Litematic Preview" Level="1">
$(for i in $(seq 1 "$n"); do echo "      <ComponentRef Id=\"C$i\"/>"; done)
    </Feature>

    <!-- Native in-process MSI custom-action DLL: handles reversible HKCU Explorer
         registration (sharing registration-v1.json with the ZIP scripts), rollback,
         MsiProcessMessage progress output, and the in-MSI setup log dialog with
         zero PowerShell or console prompts. -->
    <Binary Id="MsiHelperDll" SourceFile="$(xml "$helper_dll")"/>

    <CustomAction Id="SetUnregisterShellData" Property="UnregisterShell" Value="[INSTALLDIR]litematic_shell.dll"/>
    <CustomAction Id="UnregisterShell" BinaryKey="MsiHelperDll" DllEntry="UnregisterShell" Execute="deferred" Return="ignore" Impersonate="yes"/>

    <!-- Each deferred action saves the prior registry values and journal first;
         its rollback action restores them exactly, and CommitShell discards them. -->
    <!-- Drop any snapshot an earlier transaction left behind (for example when its
         commit actions were skipped) before this transaction schedules rollback. -->
    <CustomAction Id="DiscardUnregisterRollback" BinaryKey="MsiHelperDll" DllEntry="DiscardUnregisterRollback" Execute="deferred" Return="ignore" Impersonate="yes"/>
    <CustomAction Id="DiscardRegisterRollback" BinaryKey="MsiHelperDll" DllEntry="DiscardRegisterRollback" Execute="deferred" Return="ignore" Impersonate="yes"/>
    <CustomAction Id="RollbackUnregisterShell" BinaryKey="MsiHelperDll" DllEntry="RollbackUnregisterShell" Execute="rollback" Return="ignore" Impersonate="yes"/>
    <CustomAction Id="RollbackRegisterShell" BinaryKey="MsiHelperDll" DllEntry="RollbackRegisterShell" Execute="rollback" Return="ignore" Impersonate="yes"/>
    <CustomAction Id="CommitShell" BinaryKey="MsiHelperDll" DllEntry="CommitShell" Execute="commit" Return="ignore" Impersonate="yes"/>

    <CustomAction Id="SetRegisterShellData" Property="RegisterShell" Value="[INSTALLDIR]litematic_shell.dll"/>
    <CustomAction Id="RegisterShell" BinaryKey="MsiHelperDll" DllEntry="RegisterShell" Execute="deferred" Return="check" Impersonate="yes"/>

    <CustomAction Id="LoadInstallLog" BinaryKey="MsiHelperDll" DllEntry="LoadInstallLog" Execute="immediate" Return="ignore"/>

    <InstallExecuteSequence>
      <!-- Place RemoveExistingProducts right after InstallInitialize (1500) so
           major upgrades remove the previous version before installing new files
           while remaining inside the Windows Installer rollback transaction. -->
      <RemoveExistingProducts Sequence="1501"/>
      <Custom Action="DiscardUnregisterRollback" Sequence="3496">REMOVE~="ALL"</Custom>
      <Custom Action="RollbackUnregisterShell" Sequence="3497">REMOVE~="ALL"</Custom>
      <Custom Action="SetUnregisterShellData" Sequence="3498">REMOVE~="ALL"</Custom>
      <Custom Action="UnregisterShell" Sequence="3499">REMOVE~="ALL"</Custom>
      <Custom Action="DiscardRegisterRollback" Sequence="4001">NOT REMOVE~="ALL"</Custom>
      <Custom Action="RollbackRegisterShell" Sequence="4002">NOT REMOVE~="ALL"</Custom>
      <Custom Action="SetRegisterShellData" Sequence="4003">NOT REMOVE~="ALL"</Custom>
      <Custom Action="RegisterShell" Sequence="4004">NOT REMOVE~="ALL"</Custom>
      <Custom Action="CommitShell" Sequence="4005"/>
    </InstallExecuteSequence>

    <UIRef Id="LitematicUI"/>
  </Product>
</Wix>
EOF
mkdir -p "$(dirname "$out")"
wixl -a x64 --extdir "$work/ext" --ext ui -o "$out" "$wxs"
# wixl drops Control/@Sorted. Without that bit, Windows Installer shows ListBox
# rows alphabetically instead of in Order, which scrambles the setup log.
msibuild "$out" -q "UPDATE \`Control\` SET \`Attributes\` = 65543 WHERE \`Dialog_\` = 'InstallLogDlg' AND \`Control\` = 'LogList'"
echo "$out ($version)"
