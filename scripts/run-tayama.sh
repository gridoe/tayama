#!/usr/bin/env bash
# Ship the cross-built binary to the Pi and run it for a bounded measurement window.
#
# Usage:
#   scripts/run-tayama.sh [seconds]
#
# Environment:
#   TAYAMA_HOST       the board, e.g. root@raspberrypi.local (or in scripts/deploy.env)
#   TAYAMA_REMOTE_DIR default /opt/tayama
#   TAYAMA_ENV_FILE   local file with TAYAMA_TOKEN etc. (default: scripts/tayama.env)
#   TAYAMA_SAMPLE     audio file to play (default: a 20-second tone, needs ffmpeg)
#   TAYAMA_VOICE_ID / TAYAMA_FILE / TAYAMA_GUILD_ID are read from the env file on the Pi
set -euo pipefail

# shellcheck source=/dev/null
[[ -f "$(dirname "$0")/deploy.env" ]] && . "$(dirname "$0")/deploy.env"
HOST="${TAYAMA_HOST:?set TAYAMA_HOST, e.g. root@raspberrypi.local, or put it in scripts/deploy.env}"
REMOTE_DIR="${TAYAMA_REMOTE_DIR:-/opt/tayama}"
SECONDS_TO_RUN="${1:-600}"
ENV_FILE="${TAYAMA_ENV_FILE:-$(dirname "$0")/tayama.env}"
BIN="$(dirname "$0")/../target/aarch64-unknown-linux-gnu/release/tayama"

[[ -f "$BIN" ]] || { echo "error: run scripts/cross-build.sh first" >&2; exit 1; }
[[ -f "$ENV_FILE" ]] || { echo "error: missing $ENV_FILE (TAYAMA_TOKEN, TAYAMA_GUILD_ID, TAYAMA_VOICE_ID, TAYAMA_FILE)" >&2; exit 1; }

# The systemd service runs the same binary and the same token; never overlap.
if ssh "$HOST" "systemctl is-active --quiet tayama" 2>/dev/null; then
    echo "error: tayama.service is running; stop it first (systemctl stop tayama)" >&2
    exit 1
fi

echo "==> copying binary"
ssh "$HOST" "mkdir -p '$REMOTE_DIR'"
scp -q "$BIN" "$HOST:$REMOTE_DIR/tayama"
scp -q "$ENV_FILE" "$HOST:$REMOTE_DIR/tayama.env"
# The audio to play: $TAYAMA_SAMPLE, or a 20-second tone made here.
SAMPLE="${TAYAMA_SAMPLE:-}"
if [[ -z "$SAMPLE" ]]; then
    SAMPLE="$(mktemp --suffix=.ogg)"
    trap 'rm -f "$SAMPLE"' EXIT
    ffmpeg -loglevel error -y -f lavfi -i sine=frequency=440:duration=20 -c:a libopus "$SAMPLE"
fi
scp -q "$SAMPLE" "$HOST:$REMOTE_DIR/sample.ogg"
ssh "$HOST" "chmod 755 '$REMOTE_DIR/tayama'; chmod 600 '$REMOTE_DIR/tayama.env'"

echo "==> running for ${SECONDS_TO_RUN}s"
ssh "$HOST" "cd '$REMOTE_DIR' && set -a && . ./tayama.env && set +a && \
  TAYAMA_SECONDS=${SECONDS_TO_RUN} ./tayama >/var/log/tayama.log 2>&1 & echo \$! > tayama.pid"
echo "    pid: $(ssh "$HOST" "cat '$REMOTE_DIR/tayama.pid'")"
echo "==> tailing for 45s"
ssh "$HOST" "timeout 45 tail -f /var/log/tayama.log" || true
echo
echo "==> sample stats from the run:"
ssh "$HOST" "grep STATS /var/log/tayama.log | tail -5"
echo "==> rss via ps:"
ssh "$HOST" "pid=\$(cat '$REMOTE_DIR/tayama.pid'); ps -o pid,rss,pcpu,etime,comm -p \$pid" || true
echo
echo "Full log: $HOST:/var/log/tayama.log"
