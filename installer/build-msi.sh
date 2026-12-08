#!/usr/bin/env bash
# Build a per-user Windows Installer package from a staged Windows x64 package
# directory (the contents of the litematic-preview-windows-x64 artifact).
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

command -v wixl >/dev/null 2>&1 || {
    echo "wixl not found (install msitools on Arch or wixl on Debian/Ubuntu)" >&2
    exit 1
}

here=$(cd "$(dirname "$0")" && pwd)
stage=$(cd "$1" && pwd)
out=$2
version=${3:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/../Cargo.toml" | head -1)}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(\.[0-9]+)?$ ]] || { echo "invalid version $version" >&2; exit 1; }

for f in litematic_shell.dll litematic-preview.exe README.md scripts/registration.ps1 scripts/install.ps1 scripts/uninstall.ps1; do
    [[ -f $stage/$f ]] || { echo "missing $f in $stage" >&2; exit 1; }
done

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
        # The MSI itself replaces the ZIP's install and uninstall wrappers.
        [[ $rel == scripts/install.ps1 || $rel == scripts/uninstall.ps1 ]] && continue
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
# Copy the stock UI extension and substitute the dialog artwork.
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
wxs=$work/litematic-preview.wxs
components . "" root
components scripts S scripts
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

    <Icon Id="ProductIcon" SourceFile="$(xml "$here/litematic-preview.ico")"/>
    <Property Id="ARPPRODUCTICON" Value="ProductIcon"/>
    <Property Id="ARPNOREPAIR" Value="1"/>
    <Property Id="ARPCOMMENTS" Value="Explorer thumbnails and interactive 3D previews for .litematic and .schem files"/>
    <Property Id="ARPURLINFOABOUT" Value="https://github.com/karilaa-dev/litematic-preview"/>

    <Directory Id="TARGETDIR" Name="SourceDir">
      <Directory Id="LocalAppDataFolder">
        <Directory Id="ProgramsDir" Name="Programs">
          <Directory Id="INSTALLDIR" Name="Litematic Preview">
$(cat "$work/root.xml")
            <Directory Id="ScriptsDir" Name="scripts">
$(cat "$work/scripts.xml")
            </Directory>
$( [[ -d $stage/third-party-notices ]] && { echo '            <Directory Id="NoticesDir" Name="third-party-notices">'; cat "$work/notices.xml"; echo '            </Directory>'; } )
          </Directory>
        </Directory>
      </Directory>
      <Directory Id="System64Folder"/>
    </Directory>

    <Feature Id="Main" Title="Litematic Preview" Level="1">
$(for i in $(seq 1 "$n"); do echo "      <ComponentRef Id=\"C$i\"/>"; done)
    </Feature>

    <!-- Registration reuses scripts/registration.ps1, which journals any
         registry values it replaces and restores them on uninstall. -Replace
         takes over an earlier ZIP installation of the current user. -->
    <CustomAction Id="FindPowerShell" Property="POWERSHELL" Value="[System64Folder]WindowsPowerShell\\v1.0\\powershell.exe"/>
    <CustomAction Id="RollbackRegisterShell" Property="POWERSHELL" Execute="rollback" Return="ignore" Impersonate="yes"
                  ExeCommand="-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File &quot;[INSTALLDIR]scripts\\registration.ps1&quot; -Mode Uninstall"/>
    <CustomAction Id="RegisterShell" Property="POWERSHELL" Execute="deferred" Return="check" Impersonate="yes"
                  ExeCommand="-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File &quot;[INSTALLDIR]scripts\\registration.ps1&quot; -Mode Install -Replace -Dll &quot;[INSTALLDIR]litematic_shell.dll&quot;"/>
    <CustomAction Id="UnregisterShell" Property="POWERSHELL" Execute="deferred" Return="ignore" Impersonate="yes"
                  ExeCommand="-NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File &quot;[INSTALLDIR]scripts\\registration.ps1&quot; -Mode Uninstall"/>

    <InstallExecuteSequence>
      <!-- wixl only orders actions after their anchors, so pin the ones that
           must also run early: the old version is removed completely (and its
           registration restored) before this one installs. -->
      <Custom Action="FindPowerShell" Sequence="1001"/>
      <RemoveExistingProducts Sequence="1401"/>
      <Custom Action="UnregisterShell" Sequence="3499">REMOVE~="ALL"</Custom>
      <Custom Action="RollbackRegisterShell" Sequence="4001">NOT REMOVE~="ALL"</Custom>
      <Custom Action="RegisterShell" Sequence="4002">NOT REMOVE~="ALL"</Custom>
    </InstallExecuteSequence>

    <UIRef Id="WixUI_Minimal"/>
  </Product>
</Wix>
EOF
mkdir -p "$(dirname "$out")"
wixl -a x64 --extdir "$work/ext" --ext ui -o "$out" "$wxs"
echo "$out ($version)"
