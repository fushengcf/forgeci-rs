#!/usr/bin/env bash
# ForgeCI (Rust) installer — run as root on the Ubuntu build box.
# Single static-ish binary; toolchains (rust/gradle/android/flutter) are provided
# by install-toolchains.sh, which is copied alongside this file.
set -euo pipefail

SRC="$(cd "$(dirname "$0")" && pwd)"
OPT=/opt/forgeci
ETC=/etc/forgeci
VAR=/var/lib/forgeci

[ "$(id -u)" -eq 0 ] || { echo "ERROR: run as root"; exit 1; }

echo "== creating service user 'forgeci' =="
id forgeci >/dev/null 2>&1 || useradd --system --create-home \
  --home-dir "$VAR" --shell /usr/sbin/nologin forgeci

echo "== directories =="
mkdir -p "$OPT" "$ETC" "$VAR/work" "$VAR/logs" "$VAR/artifacts" "$VAR/cargo-target"
chown -R forgeci:forgeci "$VAR"

echo "== binary =="
if [ -f "$SRC/forgeci" ]; then
  install -m 0755 "$SRC/forgeci" "$OPT/forgeci"
elif command -v cargo >/dev/null 2>&1; then
  echo "no prebuilt binary; building from source"
  (cd "$SRC" && cargo build --release)
  install -m 0755 "$SRC/target/release/forgeci" "$OPT/forgeci"
else
  echo "ERROR: no prebuilt binary and no cargo; build first with 'cargo build --release'"
  exit 1
fi

echo "== config =="
if [ -f "$SRC/config.json" ]; then
  install -m 0640 -o root -g forgeci "$SRC/config.json" "$ETC/config.json"
elif [ ! -f "$ETC/config.json" ]; then
  echo "ERROR: no $ETC/config.json and no config.json next to installer"
  exit 1
fi

echo "== toolchains =="
if [ -f "$SRC/install-toolchains.sh" ]; then
  bash "$SRC/install-toolchains.sh"
fi

echo "== systemd unit =="
install -m 0644 "$SRC/forgeci.service" /etc/systemd/system/forgeci.service
systemctl daemon-reload
systemctl enable --now forgeci.service
sleep 2
systemctl --no-pager --lines 15 status forgeci.service || true
echo "== done. Dashboard: http://$(hostname -I | awk '{print $1}'):$(python3 -c 'import json;print(json.load(open("/etc/forgeci/config.json"))["web"].get("port",8080))' 2>/dev/null || echo 8095) =="
