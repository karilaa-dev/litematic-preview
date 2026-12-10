#!/usr/bin/env bash
# Build a per-user Windows Installer package from a staged Windows x64 package
# directory (the contents of the litematic-preview-windows-x64-stage artifact).
#
#   installer/build-msi.sh STAGE_DIR OUTPUT.msi [VERSION]
#
# Requires wixl from msitools (Arch: msitools, Debian/Ubuntu: wixl). VERSION
# defaults to the workspace version and may carry a SemVer prerelease or build
# suffix (0.2.0-rc.1, 0.2.0+abc), which the numeric MSI version drops. Windows
# Installer upgrades compare only its first three fields, and same-version
# upgrades are allowed, so nightlies and an rc followed by its release replace
# the installed product.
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
msi_version=${version%%+*}
msi_version=${msi_version%%-*}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(\.[0-9]+)?(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$ &&
    $msi_version =~ ^[0-9]+\.[0-9]+\.[0-9]+(\.[0-9]+)?$ ]] || { echo "invalid version $version" >&2; exit 1; }

for f in litematic_shell.dll litematic-preview.exe README.md; do
    [[ -f $stage/$f ]] || { echo "missing $f in $stage" >&2; exit 1; }
done

for f in notice.rtf notice.ru.rtf l10n/en.tsv l10n/ru.tsv; do
    [[ -f $here/$f ]] || { echo "missing $here/$f" >&2; exit 1; }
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

# Emit ASCII-only English UI strings from installer/l10n/en.tsv as Property table
# defaults. At install time, SelectUiLanguage reads the UTF-8 Binary stream L10nRu
# (installer/l10n/ru.tsv) and overrides every LP_* property via MsiSetPropertyW when
# the Windows display language is Russian (or LITEMATIC_LANG=ru is passed).
emit_l10n_properties() {
    local tsv=$1 out=$2 line_no=0 key val
    declare -A seen=()
    printf '    <Property Id="LP_LANG" Value="en"/>\n' >"$out"
    while IFS= read -r line || [[ -n $line ]]; do
        line_no=$((line_no + 1))
        line=${line%$'\r'}
        [[ -z ${line//[[:space:]]/} || $line == \#* ]] && continue
        if [[ $line != *$'\t'* ]]; then
            echo "$tsv:$line_no: expected KEY<TAB>VALUE" >&2
            exit 1
        fi
        key=${line%%$'\t'*}
        val=${line#*$'\t'}
        if [[ ! $key =~ ^LP_[A-Za-z0-9_]+$ || ${#key} -gt 72 ]]; then
            echo "$tsv:$line_no: invalid l10n key '$key'" >&2
            exit 1
        fi
        if [[ -z $val || $val == *$'\t'* ]]; then
            echo "$tsv:$line_no: invalid value for '$key'" >&2
            exit 1
        fi
        if ! LC_ALL=C grep -qx '[ -~]\+' <<<"$val"; then
            echo "$tsv:$line_no: en.tsv value for '$key' must be printable ASCII" >&2
            exit 1
        fi
        if [[ -n ${seen[$key]:-} ]]; then
            echo "$tsv:$line_no: duplicate l10n key '$key'" >&2
            exit 1
        fi
        seen[$key]=1
        printf '    <Property Id="%s" Value="%s"/>\n' "$key" "$(xml "$val")" >>"$out"
    done <"$tsv"
}

# wixl 0.106 reads ScrollableText SourceFiles from the .wxs directory.
work=$(mktemp -d)
trap '[[ -n ${KEEP_WXS:-} ]] || rm -rf "$work"' EXIT
cp "$here/notice.rtf" "$work/License.rtf"
cp "$here/notice.ru.rtf" "$work/License.ru.rtf"

# Copy the stock UI extension and substitute the dialog artwork and localized
# wizard dialogs from installer/ui/*.wxs.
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
cp "$here/ui/"*.wxs "$work/ext/ui/"

wxs=$work/litematic-preview.wxs
components . "" root
[[ -d $stage/third-party-notices ]] && components third-party-notices N notices
emit_l10n_properties "$here/l10n/en.tsv" "$work/l10n-en.xml"

cat >"$wxs" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<Wix xmlns="http://schemas.microsoft.com/wix/2006/wi">
  <Product Id="*" Name="Litematic Preview" Language="1033" Version="$msi_version"
           Manufacturer="Litematic Preview" UpgradeCode="4721EB5E-DBF9-4C9C-B866-AB0053539461">
    <Package InstallerVersion="500" Compressed="yes" InstallScope="perUser"
             Description="Explorer thumbnails and 3D previews for Minecraft schematics"
             Comments="Registers .litematic and .schem thumbnail and preview handlers for the current user."/>
    <Media Id="1" Cabinet="files.cab" EmbedCab="yes"/>
    <MajorUpgrade DowngradeErrorMessage="[LP_DowngradeError]" AllowSameVersionUpgrades="yes"/>

    <!-- Require the x64 Visual C++ v14 runtime before installing or upgrading,
         while always allowing uninstall/maintenance of an existing install.
         With the full wizard, VcRuntimeDlg handles a missing runtime as a setup
         step, so the client-side check is deferred to it through a private
         property; the execute sequence never sees that property and still
         enforces the condition (which stays English for silent/basic-UI runs). -->
    <Property Id="VCRUNTIME_X64_INSTALLED">
      <RegistrySearch Id="VcRuntimeX64" Root="HKLM" Key="SOFTWARE\\Microsoft\\VisualStudio\\14.0\\VC\\Runtimes\\x64" Name="Installed" Type="raw" Win64="yes"/>
    </Property>
    <Property Id="VCRUNTIME_WOW64_INSTALLED">
      <RegistrySearch Id="VcRuntimeWow64" Root="HKLM" Key="SOFTWARE\\Microsoft\\VisualStudio\\14.0\\VC\\Runtimes\\x64" Name="Installed" Type="raw" Win64="no"/>
    </Property>
    <Condition Message="Litematic Preview requires the Microsoft Visual C++ Redistributable (x64). Install it from https://aka.ms/vc14/vc_redist.x64.exe, then run this installer again.">Installed OR VcRuntimeCheckInWizard OR VCRUNTIME_X64_INSTALLED = "#1" OR VCRUNTIME_WOW64_INSTALLED = "#1"</Condition>
    <CustomAction Id="SelectUiLanguage" BinaryKey="MsiHelperDll" DllEntry="SelectUiLanguage" Execute="immediate" Return="ignore"/>
    <CustomAction Id="DeferVcRuntimeCheckToWizard" Property="VcRuntimeCheckInWizard" Value="1"/>
    <CustomAction Id="DetectVcRuntime" BinaryKey="MsiHelperDll" DllEntry="DetectVcRuntime" Execute="immediate" Return="ignore"/>
    <InstallUISequence>
      <!-- Run language selection first so PrepareDlg (49), LaunchConditions (100),
           and all wizard dialogs resolve localized LP_* properties. -->
      <Custom Action="SelectUiLanguage" Sequence="1"/>
      <Custom Action="DeferVcRuntimeCheckToWizard" Sequence="2">UILevel = 5</Custom>
    </InstallUISequence>

    <Icon Id="ProductIcon" SourceFile="$(xml "$here/litematic-preview.ico")"/>
    <Property Id="ARPPRODUCTICON" Value="ProductIcon"/>
    <Property Id="ARPNOREPAIR" Value="1"/>
    <Property Id="ARPCOMMENTS" Value="Explorer thumbnails and interactive 3D previews for .litematic and .schem files"/>
    <Property Id="ARPURLINFOABOUT" Value="https://github.com/karilaa-dev/litematic-preview"/>

    <!-- Default English wizard strings; SelectUiLanguage replaces them at runtime
         from the embedded L10nRu stream when Russian UI is selected. -->
$(cat "$work/l10n-en.xml")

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

    <!-- Native in-process MSI custom-action DLL: handles runtime UI language
         selection, reversible HKCU Explorer registration (sharing
         registration-v1.json with the ZIP scripts), rollback, MsiProcessMessage
         progress output, and the in-MSI setup log dialog with zero PowerShell
         or console prompts. -->
    <Binary Id="MsiHelperDll" SourceFile="$(xml "$helper_dll")"/>
    <Binary Id="L10nRu" SourceFile="$(xml "$here/l10n/ru.tsv")"/>

    <CustomAction Id="SetUnregisterShellData" Property="UnregisterShell" Value="[INSTALLDIR]litematic_shell.dll"/>
    <!-- Fails only when cleanup genuinely fails. A missing, foreign, or corrupt
         journal is logged and skipped so the product always stays removable. -->
    <CustomAction Id="UnregisterShell" BinaryKey="MsiHelperDll" DllEntry="UnregisterShell" Execute="deferred" Return="check" Impersonate="yes"/>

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
echo "$out ($version, MSI $msi_version)"
