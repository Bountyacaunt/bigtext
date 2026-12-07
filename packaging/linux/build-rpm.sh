#!/usr/bin/env bash
# Builds a .rpm from release binaries: build-rpm.sh VERSION BIN_DIR OUT.rpm
# The same files as the .deb (build-deb.sh), for Fedora, RHEL and openSUSE; needs rpmbuild.
set -euo pipefail
version="$1"
bin="$(cd "$2" && pwd)"
out="$3"
here="$(cd "$(dirname "$0")" && pwd)"
top="$(mktemp -d)"
trap 'rm -rf "$top"' EXIT

stage="$top/stage"
install -Dm755 "$bin/bigtext" "$stage/usr/bin/bigtext"
install -Dm755 "$bin/bigtext-cli" "$stage/usr/bin/bigtext-cli"
install -Dm644 "$here/bigtext.desktop" "$stage/usr/share/applications/bigtext.desktop"
install -Dm644 "$here/../../assets/icon-256.png" "$stage/usr/share/icons/hicolor/256x256/apps/bigtext.png"
# Where rpm-based systems keep licenses; the update check also tells an rpm install by it.
install -Dm644 "$here/../../LICENSE" "$stage/usr/share/licenses/bigtext/LICENSE"
install -Dm644 "$here/../../LICENSE-PHOSPHOR" "$stage/usr/share/licenses/bigtext/LICENSE-PHOSPHOR"
bash "$here/metainfo.sh" "$stage/usr/share/metainfo/io.github.erkinbek.bigtext.metainfo.xml"

# libc and libgcc come from the binaries (rpm reads their ELF headers, glibc version included),
# so rpm refuses a system the binaries cannot start on. The window libraries are loaded at run
# time, not linked, so they are listed by hand, the same as the .deb's; by soname, which Fedora,
# RHEL and openSUSE all provide under their own package names.
requires="$(printf 'Requires: %s()(64bit)\n' libGL.so.1 libEGL.so.1 libX11.so.6 libX11-xcb.so.1 \
  libXcursor.so.1 libXi.so.6 libxkbcommon.so.0 libxkbcommon-x11.so.0 libwayland-client.so.0 \
  libwayland-egl.so.1)"

mkdir -p "$top/SPECS"
cat > "$top/SPECS/bigtext.spec" <<EOF
Name: bigtext
Version: $version
Release: 1
Summary: Text editor for huge files
License: MIT
URL: https://github.com/Erkinbek/bigtext
BuildArch: x86_64
$requires
# Prebuilt and already stripped: no debuginfo package, no strip or other post-install passes.
%global debug_package %{nil}
%global __os_install_post %{nil}
%global _build_id_links none
# xz like the .deb: with rpmbuild's default (gzip) the package is 5 MB larger.
%global _binary_payload w6.xzdio

%description
BigText opens 1-50+ GB files without loading them into memory: streaming search,
replace and atomic saves, log tools (levels, time histogram, merging logs),
CSV tables and JSON tools. Includes bigtext-cli for scripts.

%install
cp -a "$stage/." %{buildroot}/

%files
/usr/bin/bigtext
/usr/bin/bigtext-cli
/usr/share/applications/bigtext.desktop
/usr/share/icons/hicolor/256x256/apps/bigtext.png
/usr/share/metainfo/io.github.erkinbek.bigtext.metainfo.xml
%license /usr/share/licenses/bigtext/LICENSE
%license /usr/share/licenses/bigtext/LICENSE-PHOSPHOR
EOF

rpmbuild -bb --define "_topdir $top" "$top/SPECS/bigtext.spec"
mkdir -p "$(dirname "$out")"
cp "$top"/RPMS/x86_64/bigtext-*.rpm "$out"
