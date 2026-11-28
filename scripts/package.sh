#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

version=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
name="kettle-$version-x86_64-linux"
out=${OUT_DIR:-target/dist}

cargo zigbuild --release --target x86_64-unknown-linux-gnu.2.35
rm -rf "$out/$name"
mkdir -p "$out/$name"
cp target/x86_64-unknown-linux-gnu/release/kettle assets/kettle.svg assets/kettle.desktop README.md LICENSE "$out/$name/"
cat > "$out/$name/install.sh" <<'INSTALL'
#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
bin_dir=${BIN_DIR:-$HOME/.local/bin}
share=${SHARE_DIR:-$HOME/.local/share}
install -Dm755 kettle "$bin_dir/kettle"
install -Dm644 kettle.svg "$share/icons/hicolor/scalable/apps/kettle.svg"
mkdir -p "$share/applications"
sed "s|^Exec=.*|Exec=$bin_dir/kettle|" kettle.desktop > "$share/applications/kettle.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$share/applications" || true
"$bin_dir/kettle" --version
INSTALL
chmod +x "$out/$name/install.sh"
tar -C "$out" -czf "$out/$name.tar.gz" "$name"
(cd "$out" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
echo "$out/$name.tar.gz"
