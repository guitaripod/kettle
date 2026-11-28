#!/usr/bin/env bash
set -euo pipefail
out=${1:?usage: headless-shot.sh out.png [seconds] [WxH]}
secs=${2:-12}
size=${3:-1280x800}
display=""
for d in $(seq 190 230); do
    [ -e "/tmp/.X11-unix/X$d" ] || { display=$d; break; }
done
[ -n "$display" ] || { echo "no free X display" >&2; exit 1; }
Xvfb ":$display" -screen 0 "${size}x24" -nolisten tcp >/dev/null 2>&1 &
xvfb=$!
trap 'kill -9 $app $xvfb 2>/dev/null || true' EXIT
for _ in $(seq 50); do [ -e "/tmp/.X11-unix/X$display" ] && break; sleep 0.1; done
env -u WAYLAND_DISPLAY DISPLAY=":$display" __GLX_VENDOR_LIBRARY_NAME=mesa LIBGL_ALWAYS_SOFTWARE=1 \
    "${KETTLE:-$(dirname "$0")/../target/release/kettle}" 2> "${TRACE_LOG:-/dev/null}" &
app=$!
sleep "$secs"
if [ -n "${KEYS:-}" ]; then
    read -ra keys <<< "$KEYS"
    python3 "$(dirname "$0")/xkey.py" ":$display" "${keys[@]}"
    sleep 1
fi
DISPLAY=":$display" import -window root "$out"
ticks() { awk '{print $14+$15}' "/proc/$app/stat"; }
t0=$(ticks); sleep 3; t1=$(ticks)
hz=$(getconf CLK_TCK)
awk -v a="$t0" -v b="$t1" -v hz="$hz" -v rss="$(ps -o rss= -p "$app")" 'BEGIN{printf "idle cpu %.1f%%, rss %.0f MB\n", (b-a)/hz/3*100, rss/1024}'
