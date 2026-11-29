#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Renders the real GTK UI with the demo library at phone and desktop sizes.
# Run under a display larger than 1280x800, for example:
#   xvfb-run -a -s "-screen 0 1920x1200x24" build-aux/screenshots.sh
set -u
cd "$(dirname "$0")/.."
if [ ! -x target/debug/podcast-gtk ]; then
  echo "Build the debug binary first: cargo build" >&2
  exit 1
fi
data=$(mktemp -d)
trap 'rm -rf "$data"' EXIT
export PODCAST_GTK_DATA_DIR="$data" GTK_A11Y=none GDK_BACKEND=x11 GSK_RENDERER=cairo
mkdir -p screenshots
status=0
shot() {
  PODCAST_GTK_SIZE="$1" PODCAST_GTK_CAPTURE_VIEW="$2" PODCAST_GTK_COLOR_SCHEME="$3" \
    PODCAST_GTK_CAPTURE="screenshots/$4-$2-$3.png" \
    timeout 25 target/debug/podcast-gtk || { echo "FAILED: $4-$2-$3" >&2; status=1; }
}
views="continue queue new shows downloads now-playing"
for scheme in light dark; do
  for view in $views; do
    shot 360x720 "$view" "$scheme" phone-360x720
    shot 1280x800 "$view" "$scheme" desktop-1280x800
  done
done
exit $status
