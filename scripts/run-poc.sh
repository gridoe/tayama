#!/usr/bin/env bash
# Ship the cross-built binary to the Pi and run it for a bounded measurement window.
#
# Usage:
#   scripts/run-poc.sh [seconds]
#
# Environment:
#   POC_HOST       default root@raspberrypi.local
#   POC_REMOTE_DIR default /opt/beatpoc
#   POC_ENV_FILE   local file with POC_TOKEN etc. (default: scripts/poc.env)
#   POC_VOICE_ID / POC_FILE / POC_GUILD_ID are read from the env file on the Pi
set -euo pipefail

HOST="${POC_HOST:-root@raspberrypi.local}"
REMOTE_DIR="${POC_REMOTE_DIR:-/opt/beatpoc}"
SECONDS_TO_RUN="${1:-600}"
ENV_FILE="${POC_ENV_FILE:-$(dirname "$0")/poc.env}"
BIN="$(dirname "$0")/../poc/target/aarch64-unknown-linux-gnu/release/beatpoc"

[[ -f "$BIN" ]] || { echo "error: run scripts/cross-build.sh first" >&2; exit 1; }
[[ -f "$ENV_FILE" ]] || { echo "error: missing $ENV_FILE (POC_TOKEN, POC_GUILD_ID, POC_VOICE_ID, POC_FILE)" >&2; exit 1; }

# The systemd service runs the same binary and the same token; never overlap.
if ssh "$HOST" "systemctl is-active --quiet tamaya" 2>/dev/null; then
    echo "error: tamaya.service is running; stop it first (systemctl stop tamaya)" >&2
    exit 1
fi

echo "==> copying binary"
ssh "$HOST" "mkdir -p '$REMOTE_DIR'"
scp -q "$BIN" "$HOST:$REMOTE_DIR/beatpoc"
scp -q "$ENV_FILE" "$HOST:$REMOTE_DIR/poc.env"
scp -q "$(dirname "$0")/../poc/assets/sample.ogg" "$HOST:$REMOTE_DIR/sample.ogg"
ssh "$HOST" "chmod 755 '$REMOTE_DIR/beatpoc'; chmod 600 '$REMOTE_DIR/poc.env'"

echo "==> running for ${SECONDS_TO_RUN}s"
ssh "$HOST" "cd '$REMOTE_DIR' && set -a && . ./poc.env && set +a && \
  POC_SECONDS=${SECONDS_TO_RUN} ./beatpoc >/var/log/beatpoc.log 2>&1 & echo \$! > beatpoc.pid"
echo "    pid: $(ssh "$HOST" "cat '$REMOTE_DIR/beatpoc.pid'")"
echo "==> tailing for 45s"
ssh "$HOST" "timeout 45 tail -f /var/log/beatpoc.log" || true
echo
echo "==> sample stats from the run:"
ssh "$HOST" "grep STATS /var/log/beatpoc.log | tail -5"
echo "==> rss via ps:"
ssh "$HOST" "pid=\$(cat '$REMOTE_DIR/beatpoc.pid'); ps -o pid,rss,pcpu,etime,comm -p \$pid" || true
echo
echo "Full log: $HOST:/var/log/beatpoc.log"
