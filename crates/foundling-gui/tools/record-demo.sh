#!/bin/sh
# Records the demo walk-through (the "video" tour in src/tour.rs) to
# docs/media/foundling-demo-<theme>.mp4: 1280x800, 30 fps, H.264.
# Needs Xvfb and ffmpeg. Run from the workspace root:
#   sh crates/foundling-gui/tools/record-demo.sh            # light and dark
#   sh crates/foundling-gui/tools/record-demo.sh light      # just one
set -eu
root=$(pwd)
themes=${1:-"light dark"}
cargo build -p foundling-gui
bin="$root/target/debug/foundling-gui"
out="$root/docs/media"
mkdir -p "$out" "$root/target/tmp"
shots=$(mktemp -d "$root/target/tmp/video.XXXXXX")
display=":$((90 + $$ % 9))"

Xvfb "$display" -screen 0 1280x800x24 -nolisten tcp >/dev/null 2>&1 &
xvfb=$!
trap 'kill $xvfb 2>/dev/null; rm -rf "$shots"' EXIT
sleep 1

# Keep the windows off the real desktop: winit prefers Wayland when it can.
unset WAYLAND_DISPLAY
# A log folder of its own: no saved zoom from real use, and no demo logs
# among the person's own.
export FOUNDLING_LOG_DIR="$(mktemp -d "$root/target/tmp/logs.XXXXXX")"
# Park the pointer in a corner so nothing shows a hover.
DISPLAY=$display xdotool mousemove 1279 799 2>/dev/null || true

for theme in $themes; do
  file="$out/foundling-demo-$theme.mp4"
  DISPLAY=$display SLINT_SCALE_FACTOR=1 FOUNDLING_THEME=$theme FOUNDLING_WINDOW=1280x800 FOUNDLING_DEMO_SPEED=1 \
    FOUNDLING_DEMO_ASK_MS=1800 FOUNDLING_TOUR="$shots" FOUNDLING_TOUR_ONLY=video \
    SLINT_BACKEND=winit-software "$bin" --demo &
  app=$!
  # Start recording once the window is on screen.
  for _ in $(seq 50); do
    DISPLAY=$display xdotool search --name Foundling >/dev/null 2>&1 && break
    sleep 0.1
  done
  sleep 0.3
  ffmpeg -loglevel error -y -f x11grab -draw_mouse 0 -video_size 1280x800 -framerate 30 -i "$display" \
    -c:v libx264 -preset slow -crf 20 -pix_fmt yuv420p -movflags +faststart "$file" &
  rec=$!
  wait $app
  kill -INT $rec
  wait $rec || true
  echo "$file: $(du -h "$file" | cut -f1)"
done
