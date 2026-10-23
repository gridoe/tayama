#!/usr/bin/env bash
# Build for the Pi, replace the binary atomically, and restart the tayama
# service.
#
#   scripts/deploy.sh
#
# The old binary is replaced by rename, so the running process never sees
# "text file busy" and a failed copy cannot leave a half-written executable.
set -euo pipefail

HOST="${TAYAMA_HOST:-root@raspberrypi.local}"
REMOTE_DIR="${TAYAMA_REMOTE_DIR:-/opt/tayama}"
SERVICE="${TAYAMA_SERVICE:-tayama}"
BIN="$(cd "$(dirname "$0")/.." && pwd)/target/aarch64-unknown-linux-gnu/release/tayama"

echo "==> building for aarch64"
PATH="$HOME/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin:$PATH" \
    "$(dirname "$0")/cross-build.sh"

[[ -f "$BIN" ]] || { echo "error: missing $BIN" >&2; exit 1; }

echo "==> preparing $HOST:$REMOTE_DIR"
ssh -i "${TAYAMA_SSH_KEY:-$HOME/.ssh/pi_key}" "$HOST" "mkdir -p '$REMOTE_DIR'"

echo "==> copying to $HOST:$REMOTE_DIR/tayama.new"
scp -q -i "${TAYAMA_SSH_KEY:-$HOME/.ssh/pi_key}" "$BIN" "$HOST:$REMOTE_DIR/tayama.new"
scp -q -i "${TAYAMA_SSH_KEY:-$HOME/.ssh/pi_key}" "$(dirname "$0")/tayama.service" "$HOST:/etc/systemd/system/${SERVICE}.service"

echo "==> installing and restarting ${SERVICE}"
ssh -i "${TAYAMA_SSH_KEY:-$HOME/.ssh/pi_key}" "$HOST" "
    set -e
    chmod 755 '$REMOTE_DIR/tayama.new'
    systemctl stop '$SERVICE' 2>/dev/null || true
    mv '$REMOTE_DIR/tayama.new' '$REMOTE_DIR/tayama'
    systemctl daemon-reload
    systemctl enable '$SERVICE' >/dev/null 2>&1 || true
    systemctl start '$SERVICE'
    sleep 3
    systemctl is-active '$SERVICE'
"

echo "==> recent log"
ssh -i "${TAYAMA_SSH_KEY:-$HOME/.ssh/pi_key}" "$HOST" \
    "journalctl -u '$SERVICE' -n 12 --no-pager" || true
