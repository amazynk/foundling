#!/bin/sh
# Render the demo tour without opening any desktop windows.
# Needs ImageMagick and GNU timeout (gtimeout on macOS). From the workspace root:
#   sh crates/foundling-gui/tools/screenshots.sh          # English, docs/screenshots
#   sh crates/foundling-gui/tools/screenshots.sh de       # German, docs/screenshots/de
set -eu
lang=${1:-en}
root=$(pwd)
out=${FOUNDLING_SHOTS_DIR:-"$root/docs/screenshots"}
[ "$lang" = en ] || out="$out/$lang"
timeout=$(command -v timeout || command -v gtimeout)
convert=$(command -v magick || command -v convert)
if command -v xvfb-run >/dev/null && [ "$(uname)" = Linux ]; then
  cargo build -p foundling-gui
  set -- xvfb-run -a -s "-screen 0 1280x900x24" "$root/target/debug/foundling-gui" --demo
else
  cargo test -p foundling-gui --bin foundling-gui --no-run
  export FOUNDLING_WINDOW=${FOUNDLING_WINDOW:-1120x820}
  set -- cargo test -p foundling-gui --bin foundling-gui tests::offscreen_tour -- --exact --ignored
fi
mkdir -p "$root/target/tmp"
tmp=$(mktemp -d "$root/target/tmp/shots.XXXXXX")
mkdir -p "$out"
# Keep the windows off the real desktop: winit prefers Wayland when it can.
unset WAYLAND_DISPLAY
# A log folder of its own: no saved zoom from real use, and no demo logs
# among the person's own.
export FOUNDLING_LOG_DIR="$(mktemp -d "$root/target/tmp/logs.XXXXXX")"
for theme in light dark; do
  for tour in ${FOUNDLING_SHOTS_TOURS:-main decline unplug worn locked phone image resume empty downloads}; do
    env SLINT_SCALE_FACTOR=1 FOUNDLING_LANG=$lang FOUNDLING_THEME=$theme FOUNDLING_DEMO_SPEED=6 FOUNDLING_TOUR="$tmp/$theme" FOUNDLING_TOUR_ONLY=$tour \
      FOUNDLING_DEMO_LAPTOP=$([ "$tour" = downloads ] || [ "$tour" = empty ] && echo 1 || echo 0) \
      FOUNDLING_DEMO_EMPTY=$([ "$tour" = empty ] && echo 1 || echo 0) \
      FOUNDLING_DEMO_DECLINE=$([ $tour = decline ] && echo 1 || echo 0) \
      FOUNDLING_DEMO_UNPLUG=$([ $tour = unplug ] && echo 1 || echo 0) \
      FOUNDLING_DEMO_LOCKED=$([ $tour = locked ] && echo 1 || echo 0) \
      FOUNDLING_DEMO_PHONE=$([ $tour = phone ] && echo 1 || echo 0) \
      FOUNDLING_DEMO_RESUME=$([ $tour = resume ] && echo 1 || echo 0) \
      SLINT_BACKEND=winit-software \
      "$timeout" 240 "$@"
  done
  for f in "$tmp/$theme"/*.ppm; do
    "$convert" "$f" "$out/$(basename "${f%.ppm}")-$theme.png"
  done
done
rm -rf "$tmp"
echo "Screenshots in $out"
