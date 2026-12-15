#!/bin/bash
# Build a Debian/Ubuntu .deb package for Foundling from compiled release binaries.
#
# Usage:
#   cargo build --release -p foundling-gui -p foundling-helper -p foundling-cli
#   packaging/linux/build-deb.sh [--check]
#
# Environment variables (optional):
#   VERSION     Package version (default: workspace version from Cargo.toml)
#   ARCH        Debian architecture (default: dpkg --print-architecture, or amd64)
#   TARGET_DIR  Cargo binary folder (default: target/release)
#   OUT_DIR     Where the .deb is written (default: target/package)

set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"

CHECK_ONLY=0
if [[ "${1:-}" == "--check" ]]; then
    CHECK_ONLY=1
fi

VERSION="${VERSION:-$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)}"
[[ -n "$VERSION" ]] || { echo "build-deb.sh: can't read version from Cargo.toml" >&2; exit 1; }
ARCH="${ARCH:-$(command -v dpkg >/dev/null 2>&1 && dpkg --print-architecture || echo amd64)}"
TARGET_DIR="${TARGET_DIR:-$root/target/release}"
OUT_DIR="${OUT_DIR:-$root/target/package}"

if [[ "$CHECK_ONLY" -eq 1 ]]; then
    echo "build-deb.sh check: VERSION=$VERSION ARCH=$ARCH TARGET_DIR=$TARGET_DIR"
    [[ -x "$here/install.sh" ]] || { echo "missing install.sh" >&2; exit 1; }
    exit 0
fi

for f in foundling-gui foundling-helper foundling; do
    if [[ ! -f "$TARGET_DIR/$f" ]]; then
        echo "build-deb.sh: missing $TARGET_DIR/$f — build release binaries first" >&2
        exit 1
    fi
done

command -v dpkg-deb >/dev/null 2>&1 || { echo "build-deb.sh: dpkg-deb is required" >&2; exit 1; }

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

pkgroot="$stage/foundling_${VERSION}_${ARCH}"
DESTDIR="$pkgroot" PREFIX=/usr TARGET_DIR="$TARGET_DIR" POLKIT_DIR=/usr/share/polkit-1/actions \
    "$here/install.sh"

# Debian/Ubuntu zsh reads vendor-completions rather than site-functions.
if [[ -f "$pkgroot/usr/share/zsh/site-functions/_foundling" ]]; then
    install -d -m 755 "$pkgroot/usr/share/zsh/vendor-completions"
    mv "$pkgroot/usr/share/zsh/site-functions/_foundling" \
        "$pkgroot/usr/share/zsh/vendor-completions/_foundling"
    rmdir "$pkgroot/usr/share/zsh/site-functions" 2>/dev/null || true
fi

# Debian Policy §12.1 requires compressed man pages.
if [[ -f "$pkgroot/usr/share/man/man1/foundling.1" ]]; then
    gzip -9n "$pkgroot/usr/share/man/man1/foundling.1"
fi

# Ensure strict permissions: root-owned helper directory.
chown -R 0:0 "$pkgroot" 2>/dev/null || true
mkdir -p "$pkgroot/DEBIAN"

installed_kb="$(du -sk "$pkgroot" | awk '{print $1}')"

cat > "$pkgroot/DEBIAN/control" <<EOF
Package: foundling
Version: ${VERSION}
Section: utils
Priority: optional
Architecture: ${ARCH}
Installed-Size: ${installed_kb}
Maintainer: Foundling Contributors <help@amazynk.com>
Homepage: https://amazynk.com/foundling/
Depends: libc6, libgcc-s1, libfontconfig1, libxkbcommon0, libxkbcommon-x11-0, libxcb1, libwayland-client0, util-linux, udev, pkexec | policykit-1
Recommends: udisks2, smartmontools
Description: Data recovery app for everyday users
 Foundling recovers deleted files and files from formatted or damaged
 drives, memory cards, USB sticks, NAS RAID/LVM storage, and disk images.
 Includes both the Slint desktop app and the headless foundling CLI, plus
 the hardened root-owned foundling-helper.
EOF

cat > "$pkgroot/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
case "$1" in
    configure)
        chown 0:0 /usr/libexec/foundling /usr/libexec/foundling/foundling-helper /usr/libexec/foundling/foundling-gui
        chmod 0755 /usr/libexec/foundling /usr/libexec/foundling/foundling-helper /usr/libexec/foundling/foundling-gui
        if command -v update-desktop-database >/dev/null 2>&1; then
            update-desktop-database -q /usr/share/applications || true
        fi
        if command -v gtk-update-icon-cache >/dev/null 2>&1; then
            gtk-update-icon-cache -q -t /usr/share/icons/hicolor || true
        fi
        ;;
esac
EOF
chmod 0755 "$pkgroot/DEBIAN/postinst"

cat > "$pkgroot/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
case "$1" in
    remove|purge)
        if command -v update-desktop-database >/dev/null 2>&1; then
            update-desktop-database -q /usr/share/applications || true
        fi
        if command -v gtk-update-icon-cache >/dev/null 2>&1; then
            gtk-update-icon-cache -q -t /usr/share/icons/hicolor || true
        fi
        ;;
esac
EOF
chmod 0755 "$pkgroot/DEBIAN/postrm"

mkdir -p "$OUT_DIR"
out_deb="$OUT_DIR/foundling_${VERSION}_${ARCH}.deb"
dpkg-deb --build --root-owner-group "$pkgroot" "$out_deb"
echo "Created $out_deb"
