#!/usr/bin/env bash
# Build for the Pi, replace the binary atomically, and restart the service.
#
#   scripts/deploy.sh
#
# The old binary is replaced by rename, so the running process never sees
# "text file busy" and a failed copy cannot leave a half-written executable.
set -euo pipefail

HOST="${POC_HOST:-root@raspberrypi.local}"
REMOTE_DIR="${POC_REMOTE_DIR:-/opt/beatpoc}"
SERVICE="${POC_SERVICE:-tamaya}"
BIN="$(cd "$(dirname "$0")/.." && pwd)/poc/target/aarch64-unknown-linux-gnu/release/beatpoc"

echo "==> building for aarch64"
PATH="$HOME/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin:$PATH" \
    "$(dirname "$0")/cross-build.sh"

[[ -f "$BIN" ]] || { echo "error: missing $BIN" >&2; exit 1; }

echo "==> copying to $HOST:$REMOTE_DIR/beatpoc.new"
scp -q -i "${POC_SSH_KEY:-$HOME/.ssh/pi_key}" "$BIN" "$HOST:$REMOTE_DIR/beatpoc.new"
scp -q -i "${POC_SSH_KEY:-$HOME/.ssh/pi_key}" "$(dirname "$0")/tamaya.service" "$HOST:/etc/systemd/system/${SERVICE}.service"

echo "==> installing and restarting ${SERVICE}"
ssh -i "${POC_SSH_KEY:-$HOME/.ssh/pi_key}" "$HOST" "
    set -e
    chmod 755 '$REMOTE_DIR/beatpoc.new'
    systemctl stop '$SERVICE' 2>/dev/null || true
    mv '$REMOTE_DIR/beatpoc.new' '$REMOTE_DIR/beatpoc'
    systemctl daemon-reload
    systemctl enable '$SERVICE' >/dev/null 2>&1 || true
    systemctl start '$SERVICE'
    sleep 3
    systemctl is-active '$SERVICE'
"

echo "==> recent log"
ssh -i "${POC_SSH_KEY:-$HOME/.ssh/pi_key}" "$HOST" \
    "journalctl -u '$SERVICE' -n 12 --no-pager" || true
