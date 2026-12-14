#!/bin/sh
# Install Foundling on Linux.
#
#   cargo build --release -p foundling-gui -p foundling-helper -p foundling-cli
#   sudo packaging/linux/install.sh
#
# Packagers: DESTDIR=/tmp/pkgroot PREFIX=/usr packaging/linux/install.sh
#
# Variables (all optional):
#   DESTDIR     staging root, prepended to every path (default: empty)
#   PREFIX      install prefix (default: /usr)
#   TARGET_DIR  where the built programs are (default: target/release)
#   POLKIT_DIR  polkit actions folder (default: /usr/share/polkit-1/actions;
#               polkit only reads this one, whatever PREFIX is)
#
# Layout (PREFIX=/usr):
#   /usr/libexec/foundling/foundling-gui      the app
#   /usr/libexec/foundling/foundling-helper   the privileged helper, started with pkexec
#   /usr/bin/foundling                        the command line; alone (no terminal)
#                                             or with --gui it opens the app
#   /usr/bin/foundling-gui -> ../libexec/foundling/foundling-gui   what the menu runs
#   /usr/share/applications/com.amazynk.Foundling.desktop
#   /usr/share/metainfo/com.amazynk.Foundling.metainfo.xml
#   /usr/share/icons/hicolor/{scalable,48x48,128x128,256x256}/apps/com.amazynk.Foundling.*
#   /usr/share/polkit-1/actions/com.amazynk.Foundling.helper.policy
#   /usr/share/licenses/foundling/LICENSE
#   /usr/share/man/man1/foundling.1
#   /usr/share/bash-completion/completions/foundling
#   /usr/share/zsh/site-functions/_foundling
#   /usr/share/fish/vendor_completions.d/foundling.fish
#
# The app finds the helper next to its own (resolved) program file, then in
# PREFIX/libexec/foundling/. The polkit policy names the helper's exact
# path, so it is rewritten here to match PREFIX.

set -eu

here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

DESTDIR=${DESTDIR:-}
PREFIX=${PREFIX:-/usr}
TARGET_DIR=${TARGET_DIR:-$root/target/release}
POLKIT_DIR=${POLKIT_DIR:-/usr/share/polkit-1/actions}

case $PREFIX in
    /*) ;;
    *) echo "install.sh: PREFIX must be an absolute path, not '$PREFIX'" >&2; exit 2 ;;
esac
PREFIX=${PREFIX%/}

libexec=${LIBEXECDIR:-$PREFIX/libexec/foundling}
libexec=${libexec%/}
for p in "$PREFIX" "$libexec"; do
    case $p in
        *\|*|*\&*|*\\*|*\<*|*\>*)
            echo "install.sh: path contains unsupported characters (| & \\ < >): '$p'" >&2
            exit 2
            ;;
    esac
done
helper=$libexec/foundling-helper

for f in foundling-gui foundling-helper foundling; do
    if [ ! -f "$TARGET_DIR/$f" ]; then
        echo "install.sh: $TARGET_DIR/$f is missing. Build it first:" >&2
        echo "  cargo build --release -p foundling-gui -p foundling-helper -p foundling-cli" >&2
        exit 1
    fi
done

installed=""
put() { # mode source destination
    install -D -m "$1" "$2" "$DESTDIR$3"
    installed="$installed
  $3"
}

put 755 "$TARGET_DIR/foundling-gui" "$libexec/foundling-gui"
put 755 "$TARGET_DIR/foundling-helper" "$helper"

install -d -m 755 "$DESTDIR$PREFIX/bin"
if [ "$libexec" = "$PREFIX/libexec/foundling" ]; then
    ln -sfn ../libexec/foundling/foundling-gui "$DESTDIR$PREFIX/bin/foundling-gui"
    installed="$installed
  $PREFIX/bin/foundling-gui -> ../libexec/foundling/foundling-gui"
else
    ln -sfn "$libexec/foundling-gui" "$DESTDIR$PREFIX/bin/foundling-gui"
    installed="$installed
  $PREFIX/bin/foundling-gui -> $libexec/foundling-gui"
fi

# `foundling` is the one command people need: the command line, which opens
# the app with --gui (or when started without a terminal). It finds the app
# in ../libexec/foundling/. Earlier versions made `foundling` a link to the
# app; remove it first so the copy doesn't go through the link.
rm -f "$DESTDIR$PREFIX/bin/foundling"
put 755 "$TARGET_DIR/foundling" "$PREFIX/bin/foundling"

put 644 "$here/com.amazynk.Foundling.desktop" "$PREFIX/share/applications/com.amazynk.Foundling.desktop"
put 644 "$here/com.amazynk.Foundling.metainfo.xml" "$PREFIX/share/metainfo/com.amazynk.Foundling.metainfo.xml"
put 644 "$root/packaging/icons/com.amazynk.Foundling.svg" "$PREFIX/share/icons/hicolor/scalable/apps/com.amazynk.Foundling.svg"
for s in 48 128 256; do
    put 644 "$root/packaging/icons/foundling-${s}.png" "$PREFIX/share/icons/hicolor/${s}x${s}/apps/com.amazynk.Foundling.png"
done

policy=$(mktemp)
trap 'rm -f "$policy"' EXIT
sed "s|<annotate key=\"org.freedesktop.policykit.exec.path\">[^<]*</annotate>|<annotate key=\"org.freedesktop.policykit.exec.path\">$helper</annotate>|" \
    "$here/com.amazynk.Foundling.helper.policy" >"$policy"
if ! grep -Fq "exec.path\">$helper<" "$policy"; then
    echo "install.sh: couldn't set the helper's path in the polkit policy" >&2
    exit 1
fi
put 644 "$policy" "$POLKIT_DIR/com.amazynk.Foundling.helper.policy"

put 644 "$root/LICENSE" "$PREFIX/share/licenses/foundling/LICENSE"
put 644 "$root/THIRD-PARTY-LICENSES.md" "$PREFIX/share/licenses/foundling/THIRD-PARTY-LICENSES.md"
put 644 "$here/foundling.1" "$PREFIX/share/man/man1/foundling.1"
put 644 "$here/completions/foundling.bash" "$PREFIX/share/bash-completion/completions/foundling"
put 644 "$here/completions/_foundling" "$PREFIX/share/zsh/site-functions/_foundling"
put 644 "$here/completions/foundling.fish" "$PREFIX/share/fish/vendor_completions.d/foundling.fish"

if [ -z "$DESTDIR" ] && command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q "$PREFIX/share/applications" || true
fi
if [ -z "$DESTDIR" ] && command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -q -t "$PREFIX/share/icons/hicolor" || true
fi

echo "Installed Foundling:$installed"
