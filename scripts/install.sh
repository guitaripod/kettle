#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

if [ "${PORTABLE:-0}" = 1 ]; then
    cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.35
    binary=target/x86_64-unknown-linux-gnu/release/kettle
else
    cargo build --release
    binary=target/release/kettle
fi

bin_dir=${BIN_DIR:-$HOME/.cargo/bin}
share=${SHARE_DIR:-$HOME/.local/share}
install -Dm755 "$binary" "$bin_dir/kettle"
install -Dm644 assets/kettle.svg "$share/icons/hicolor/scalable/apps/kettle.svg"
sed "s|^Exec=.*|Exec=$bin_dir/kettle|" assets/kettle.desktop > "$share/applications/kettle.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$share/applications" || true
"$bin_dir/kettle" --version
