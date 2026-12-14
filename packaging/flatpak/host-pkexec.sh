#!/bin/sh
# `pkexec` for Foundling inside its Flatpak. Installed as /app/bin/pkexec.
#
# The sandbox has no pkexec, and nothing inside it may become root. The app
# runs `pkexec <helper> --stdio` (foundling-ipc); since the runtime has no
# pkexec in /usr/bin, the app finds this script through $PATH instead. It runs
# the *host's* pkexec on the helper shipped in this Flatpak, through
# `flatpak-spawn --host` (needs --talk-name=org.freedesktop.Flatpak):
#
#   pkexec /app/libexec/foundling/foundling-helper --stdio
#   -> flatpak-spawn --host pkexec <app-path>/libexec/foundling/foundling-helper --stdio
#
# The helper's stdin/stdout are the app's pipes (flatpak-spawn passes the file
# descriptors through), and pkexec's exit code comes back unchanged, so "the
# person said no" (126/127) still reads as declined.
#
# Safety: the helper then runs as root on the host. That is only acceptable
# if nobody but root could have changed it, so the host-side copy and every
# folder above it must be owned by root and not writable by anyone else. A
# system-wide install (`flatpak install --system`, under /var/lib/flatpak)
# passes; a per-user install (~/.local/share/flatpak) does not, because any
# program the person runs could replace the helper there and get root the
# next time they type their password.
#
# The helper is linked statically (see the manifest), so it doesn't depend on
# the runtime's libraries, which don't exist outside the sandbox.

set -eu

helper=/app/libexec/foundling/foundling-helper

die() {
    echo "Foundling (Flatpak): $*" >&2
    exit 1
}

[ "$#" -ge 1 ] || die "usage: pkexec $helper ARGS..."
# Only ever Foundling's own helper: this is not a general way out of the sandbox.
[ "$1" = "$helper" ] || die "this pkexec only starts Foundling's helper, not $1"
shift

[ -r /.flatpak-info ] || die "not running inside a Flatpak"
app_path=$(sed -n 's/^app-path=//p' /.flatpak-info | head -n 1)
[ -n "$app_path" ] || die "can't tell where the Flatpak is installed"

host_helper="$app_path${helper#/app}"

# Checked on the host, where the real owners are visible (inside the sandbox
# root-owned files show up as "nobody"). Prints the resolved path when the
# helper and every folder above it are root's alone.
# shellcheck disable=SC2016 # expanded by the host's sh, not here
check='
p=$(readlink -f -- "$1") || exit 1
out=$p
while :; do
    s=$(stat -c "%u %a" -- "$p") || exit 1
    uid=${s% *}
    mode=${s#* }
    if [ "$uid" != 0 ] || [ $(( 0$mode & 022 )) -ne 0 ]; then
        echo "$p is not root-only (owner $uid, mode $mode)" >&2
        exit 3
    fi
    [ "$p" = / ] && break
    p=$(dirname -- "$p")
done
printf "%s\n" "$out"
'
if ! resolved=$(flatpak-spawn --host sh -c "$check" sh "$host_helper"); then
    die "the helper must be installed system-wide to read drives safely. Install Foundling with 'flatpak install --system', or use the native package."
fi
[ -n "$resolved" ] || die "can't find the helper on the host ($host_helper)"

exec flatpak-spawn --host pkexec "$resolved" "$@"
