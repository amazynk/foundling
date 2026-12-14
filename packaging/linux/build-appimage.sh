#!/bin/bash
# Build a portable Linux AppImage for Foundling (for disk-image recovery & non-root use).
#
# IMPORTANT: AppImages run inside a user-owned FUSE mount (`nosuid`), so a
# privileged root-owned helper inside the AppImage cannot obtain elevated
# permissions via pkexec. Raw block-device recovery requires the native
# distribution package (.deb/.rpm/install.sh) or running the AppImage as root;
# disk-image and NAS-folder recovery work unprivileged inside the AppImage.
#
# Usage:
#   cargo build --release -p foundling-gui -p foundling-cli
#   packaging/linux/build-appimage.sh [--check]

set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"

CHECK_ONLY=0
if [[ "${1:-}" == "--check" ]]; then
    CHECK_ONLY=1
fi

VERSION="${VERSION:-$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)}"
[[ -n "$VERSION" ]] || { echo "build-appimage.sh: can't read version from Cargo.toml" >&2; exit 1; }
ARCH="${ARCH:-$(uname -m)}"
TARGET_DIR="${TARGET_DIR:-$root/target/release}"
OUT_DIR="${OUT_DIR:-$root/target/package}"

if [[ "$CHECK_ONLY" -eq 1 ]]; then
    echo "build-appimage.sh check: VERSION=$VERSION ARCH=$ARCH TARGET_DIR=$TARGET_DIR"
    [[ -f "$here/com.amazynk.Foundling.desktop" ]] || { echo "missing desktop entry" >&2; exit 1; }
    exit 0
fi

for f in foundling-gui foundling; do
    if [[ ! -f "$TARGET_DIR/$f" ]]; then
        echo "build-appimage.sh: missing $TARGET_DIR/$f — build release binaries first" >&2
        exit 1
    fi
done

command -v appimagetool >/dev/null 2>&1 || { echo "build-appimage.sh: appimagetool is required" >&2; exit 1; }

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

appdir="$stage/Foundling.AppDir"
mkdir -p \
    "$appdir/usr/bin" \
    "$appdir/usr/share/applications" \
    "$appdir/usr/share/licenses/foundling" \
    "$appdir/usr/share/metainfo" \
    "$appdir/usr/share/icons/hicolor/scalable/apps" \
    "$appdir/usr/share/icons/hicolor/256x256/apps"

install -m 755 "$TARGET_DIR/foundling-gui" "$appdir/usr/bin/foundling-gui"
install -m 755 "$TARGET_DIR/foundling" "$appdir/usr/bin/foundling"
install -m 644 "$root/LICENSE" "$appdir/usr/share/licenses/foundling/LICENSE"
install -m 644 "$root/THIRD-PARTY-LICENSES.md" "$appdir/usr/share/licenses/foundling/THIRD-PARTY-LICENSES.md"
install -m 644 "$here/com.amazynk.Foundling.desktop" "$appdir/com.amazynk.Foundling.desktop"
install -m 644 "$here/com.amazynk.Foundling.desktop" "$appdir/usr/share/applications/com.amazynk.Foundling.desktop"
install -m 644 "$here/com.amazynk.Foundling.metainfo.xml" "$appdir/usr/share/metainfo/com.amazynk.Foundling.metainfo.xml"
install -m 644 "$root/packaging/icons/com.amazynk.Foundling.svg" "$appdir/com.amazynk.Foundling.svg"
install -m 644 "$root/packaging/icons/com.amazynk.Foundling.svg" "$appdir/usr/share/icons/hicolor/scalable/apps/com.amazynk.Foundling.svg"
install -m 644 "$root/packaging/icons/foundling-256.png" "$appdir/.DirIcon"
install -m 644 "$root/packaging/icons/foundling-256.png" "$appdir/usr/share/icons/hicolor/256x256/apps/com.amazynk.Foundling.png"

cat > "$appdir/AppRun" <<'EOF'
#!/bin/sh
set -e
HERE="$(dirname "$(readlink -f "$0")")"
export PATH="$HERE/usr/bin:$PATH"
if [ -d "$HERE/usr/lib" ]; then
    export LD_LIBRARY_PATH="$HERE/usr/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
fi
if [ "${1:-}" = "--cli" ]; then
    shift
    exec "$HERE/usr/bin/foundling" --cli ${1+"$@"}
fi
exec "$HERE/usr/bin/foundling-gui" ${1+"$@"}
EOF
chmod 755 "$appdir/AppRun"

mkdir -p "$OUT_DIR"
out_appimage="$OUT_DIR/Foundling-${VERSION}-${ARCH}.AppImage"
ARCH="$ARCH" appimagetool "$appdir" "$out_appimage"
echo "Created $out_appimage"
