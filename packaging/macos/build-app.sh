#!/bin/sh
# Build Foundling.app and Foundling-<version>-macos.dmg (run on a Mac, from
# anywhere in the repository):
#
#   packaging/macos/build-app.sh
#
# Needs: Xcode command-line tools (lipo, codesign, iconutil, sips, hdiutil,
# notarytool, stapler) and the toolchain from rust-toolchain.toml.
#
# Output in target/macos/: Foundling.app and Foundling-<version>-macos.dmg
#
# Bundle layout:
#   Foundling.app/Contents/Info.plist
#   Foundling.app/Contents/MacOS/foundling-gui      the app (CFBundleExecutable)
#   Foundling.app/Contents/MacOS/foundling-helper   found next to the app; started as root
#                                                   through the system's password prompt
#   Foundling.app/Contents/MacOS/foundling          the command line; `foundling --gui`
#                                                   opens the app next to it (also through
#                                                   a link, e.g. from /usr/local/bin)
#   Foundling.app/Contents/Resources/Foundling.icns
#
# Finder, the Dock and Launchpad start CFBundleExecutable, the app itself.
#
# Environment (all optional; without them the result is ad-hoc signed and
# not notarized, fine for testing on your own Mac, refused by Gatekeeper
# elsewhere):
#   ARCHS                          Rust targets to build and join with lipo
#                                  (default: "aarch64-apple-darwin x86_64-apple-darwin")
#   FOUNDLING_MAC_SIGN_IDENTITY    e.g. "Developer ID Application: Jane Doe (TEAMID1234)",
#                                  already in the keychain (CI imports it first)
#   Notarization, with an App Store Connect API key (preferred):
#   FOUNDLING_NOTARY_KEY_ID, FOUNDLING_NOTARY_ISSUER_ID,
#   FOUNDLING_NOTARY_KEY_P8_BASE64 (the AuthKey_XXXX.p8 file, base64-encoded)
#   or with an Apple ID:
#   FOUNDLING_NOTARY_APPLE_ID, FOUNDLING_NOTARY_PASSWORD (an app-specific
#   password), FOUNDLING_MAC_TEAM_ID

set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
cd "$root"

ARCHS=${ARCHS:-"aarch64-apple-darwin x86_64-apple-darwin"}
out=$root/target/macos
app=$out/Foundling.app
# The first `version = ` in the root Cargo.toml is [workspace.package]'s.
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
[ -n "$version" ] || { echo "build-app.sh: can't read the version from Cargo.toml" >&2; exit 1; }
dmg=$out/Foundling-$version-macos.dmg

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# ------------------------------------------------------------------ build
export MACOSX_DEPLOYMENT_TARGET=11.0
# Panic locations can include the build account and Slint's generated source.
# Cargo's encoded form keeps spaces in a home or checkout path intact.
sep=$(printf '\037')
flags=${CARGO_ENCODED_RUSTFLAGS:-$(printf '%s' "${RUSTFLAGS:-}" | tr -s ' ' '\037')}
flags="${flags:+$flags$sep}--remap-path-prefix=$HOME=/build"
export CARGO_ENCODED_RUSTFLAGS="$flags$sep--remap-path-prefix=$root=/build/foundling"
case ${1:-} in
    ''|--build-only|--package-only) ;;
    *) echo "usage: build-app.sh [--build-only|--package-only]" >&2; exit 2 ;;
esac
if [ "${1:-}" != --package-only ]; then
    for t in $ARCHS; do
        rustup target add "$t"
        # The optional check stays inactive until UPDATE_URL is set.
        cargo build --release --locked --target "$t" -p foundling-gui -p foundling-helper -p foundling-cli \
            --features foundling-gui/update-check
    done
    [ "${1:-}" != --build-only ] || exit 0
fi

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
for b in foundling-gui foundling-helper foundling; do
    set --
    for t in $ARCHS; do set -- "$@" "target/$t/release/$b"; done
    lipo -create -output "$app/Contents/MacOS/$b" "$@"
done
sed "s/@VERSION@/$version/g" "$here/Info.plist" >"$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"
printf 'APPL????' >"$app/Contents/PkgInfo"
cp LICENSE "$app/Contents/Resources/LICENSE"
cp THIRD-PARTY-LICENSES.md "$app/Contents/Resources/THIRD-PARTY-LICENSES.md"
cp packaging/linux/foundling.1 "$app/Contents/Resources/foundling.1"

# ------------------------------------------------------------------ icon
iconset=$tmp/Foundling.iconset
mkdir -p "$iconset"
src=packaging/icons/foundling-1024.png
for s in 16 32 128 256 512; do
    sips -z "$s" "$s" "$src" --out "$iconset/icon_${s}x${s}.png" >/dev/null
    d=$((s * 2))
    sips -z "$d" "$d" "$src" --out "$iconset/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns -o "$app/Contents/Resources/Foundling.icns" "$iconset"

# ------------------------------------------------------------------ sign
identity=${FOUNDLING_MAC_SIGN_IDENTITY:-}
sign() { # paths...
    if [ -n "$identity" ]; then
        # Hardened runtime and a secure timestamp: both required for notarization.
        codesign --force --timestamp --options runtime --sign "$identity" "$@"
    else
        codesign --force --sign - "$@"
    fi
}
# Inside out: the helper and the tool first, then the bundle (which seals
# the app's own executable and everything else). No --deep.
sign "$app/Contents/MacOS/foundling-helper" "$app/Contents/MacOS/foundling"
sign "$app"
codesign --verify --deep --strict --verbose=2 "$app"
[ -n "$identity" ] || echo "build-app.sh: FOUNDLING_MAC_SIGN_IDENTITY not set: ad-hoc signed, not notarized"

# ------------------------------------------------------------------ notarize
notary_ready() {
    [ -n "$identity" ] && {
        { [ -n "${FOUNDLING_NOTARY_KEY_ID:-}" ] && [ -n "${FOUNDLING_NOTARY_ISSUER_ID:-}" ] &&
            [ -n "${FOUNDLING_NOTARY_KEY_P8_BASE64:-}" ]; } ||
            { [ -n "${FOUNDLING_NOTARY_APPLE_ID:-}" ] && [ -n "${FOUNDLING_NOTARY_PASSWORD:-}" ] &&
                [ -n "${FOUNDLING_MAC_TEAM_ID:-}" ]; }
    }
}
notarize() { # file (a .zip or .dmg); fails unless Apple accepts it
    if [ -n "${FOUNDLING_NOTARY_KEY_ID:-}" ] && [ -n "${FOUNDLING_NOTARY_ISSUER_ID:-}" ] && [ -n "${FOUNDLING_NOTARY_KEY_P8_BASE64:-}" ]; then
        key=$tmp/AuthKey.p8
        printf '%s' "$FOUNDLING_NOTARY_KEY_P8_BASE64" | base64 -D >"$key"
        set -- "$1" --key "$key" --key-id "$FOUNDLING_NOTARY_KEY_ID" --issuer "$FOUNDLING_NOTARY_ISSUER_ID"
    else
        set -- "$1" --apple-id "$FOUNDLING_NOTARY_APPLE_ID" --password "$FOUNDLING_NOTARY_PASSWORD" \
            --team-id "$FOUNDLING_MAC_TEAM_ID"
    fi
    result=$tmp/notary.plist
    xcrun notarytool submit "$@" --wait --timeout 1h --output-format plist >"$result"
    status=$(plutil -extract status raw "$result")
    if [ "$status" != Accepted ]; then
        id=$(plutil -extract id raw "$result" || true)
        echo "build-app.sh: notarization of $1 ended with status '$status'. Apple's log:" >&2
        shift
        [ -n "$id" ] && xcrun notarytool log "$id" "$@" >&2 || true
        exit 1
    fi
}

if notary_ready; then
    # The app first (so it is stapled even after it's copied out of the
    # disk image and opened offline), then the disk image.
    ditto -c -k --keepParent "$app" "$tmp/Foundling.zip"
    notarize "$tmp/Foundling.zip"
    xcrun stapler staple "$app"
    xcrun stapler validate "$app"
else
    echo "build-app.sh: notarization credentials not set: skipping notarization"
fi

# ------------------------------------------------------------------ disk image
stage=$tmp/dmg
mkdir -p "$stage"
ditto "$app" "$stage/Foundling.app"
ln -s /Applications "$stage/Applications"
rm -f "$dmg"
hdiutil create -volname Foundling -srcfolder "$stage" -fs HFS+ -format UDZO -ov "$dmg"
if [ -n "$identity" ]; then
    codesign --force --timestamp --sign "$identity" "$dmg"
fi
if notary_ready; then
    notarize "$dmg"
    xcrun stapler staple "$dmg"
    xcrun stapler validate "$dmg"
    codesign --verify --strict "$dmg"
    spctl --assess --type open --context context:primary-signature --verbose=2 "$dmg"
    spctl --assess --type execute --verbose=2 "$app"
fi

hdiutil verify "$dmg" >/dev/null
echo "Built $app"
echo "Built $dmg"
