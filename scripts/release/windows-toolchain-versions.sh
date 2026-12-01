#!/usr/bin/env bash
# Prints the runner image and the MSVC / Windows SDK versions a Windows release build links with, so a later
# byte difference between two builds can be attributed to a toolchain change. Informational: never fails.
#
#   scripts/release/windows-toolchain-versions.sh <rust-target>
set -uo pipefail
case "${1:-}" in
  x86_64-*) arch=x64 ;;
  aarch64-*) arch=arm64 ;;
  *) echo "usage: $0 <x86_64-pc-windows-msvc|aarch64-pc-windows-msvc>" >&2; exit 2 ;;
esac
echo "ImageOS=${ImageOS:-?} ImageVersion=${ImageVersion:-?} PROCESSOR_ARCHITECTURE=${PROCESSOR_ARCHITECTURE:-?}"
vswhere="/c/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe"
vs=$("$vswhere" -latest -products '*' -property installationPath 2>/dev/null | tr -d '\r')
echo "Visual Studio: $("$vswhere" -latest -products '*' -property catalog_productDisplayVersion 2>/dev/null | tr -d '\r') at $vs"
vs=$(cygpath -u "$vs" 2>/dev/null) || vs=
vct=$(tr -d '\r' < "$vs/VC/Auxiliary/Build/Microsoft.VCToolsVersion.default.txt" 2>/dev/null)
echo "VC tools (default): ${vct:-?}"
for host in HostARM64 Hostx64; do
  bin="$vs/VC/Tools/MSVC/$vct/bin/$host/$arch"
  [ -x "$bin/cl.exe" ] || continue
  # cl and link print their banner on stderr when run without inputs.
  echo "$host/$arch cl.exe:   $("$bin/cl.exe" 2>&1 | tr -d '\r' | head -1)"
  echo "$host/$arch link.exe: $("$bin/link.exe" 2>&1 | tr -d '\r' | head -1)"
done
sdk=$(for d in "/c/Program Files (x86)/Windows Kits/10/Include"/10.*; do [ -d "$d" ] && basename "$d"; done | sort -V | tail -1)
echo "Windows SDK (newest, the one cc-rs picks): ${sdk:-?}"
exit 0
