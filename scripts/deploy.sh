#!/usr/bin/env bash
# Build for the Pi and restart the bot there, in Docker or as a systemd service.
#
#   scripts/deploy.sh
#   TAYAMA_BINARY=path/to/tayama scripts/deploy.sh   # deploy a binary built
#                                                    # elsewhere, e.g. a release
#
# Docker (the default): the binary is cross-built here and wrapped on the Pi in
# a small image from scripts/Dockerfile.prebuilt, since compiling on the Pi
# would take too long and not fit in its memory. It runs with the repository's
# compose.yaml from $REMOTE_DIR, with $REMOTE_DIR/tayama.env as its .env.
#
# TAYAMA_DEPLOY=service: the old binary is replaced by rename, so the running
# process never sees "text file busy" and a failed copy cannot leave a
# half-written executable.
#
# The board is named by TAYAMA_HOST, set in the environment or kept in
# scripts/deploy.env (ignored by git), e.g. TAYAMA_HOST=root@raspberrypi.local.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# shellcheck source=/dev/null
[[ -f "$ROOT/scripts/deploy.env" ]] && . "$ROOT/scripts/deploy.env"
HOST="${TAYAMA_HOST:?set TAYAMA_HOST, e.g. root@raspberrypi.local, or put it in scripts/deploy.env}"
REMOTE_DIR="${TAYAMA_REMOTE_DIR:-/opt/tayama}"
SERVICE="${TAYAMA_SERVICE:-tayama}"
MODE="${TAYAMA_DEPLOY:-docker}"
KEY="${TAYAMA_SSH_KEY:-$HOME/.ssh/pi_key}"
BIN="${TAYAMA_BINARY:-$ROOT/target/aarch64-unknown-linux-gnu/release/tayama}"

case "$MODE" in
    docker | service) ;;
    *) echo "error: TAYAMA_DEPLOY must be docker or service" >&2; exit 1 ;;
esac

if [[ -n "${TAYAMA_BINARY:-}" ]]; then
    echo "==> using $BIN"
else
    echo "==> building for aarch64"
    PATH="$HOME/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin:$PATH" \
        "$ROOT/scripts/cross-build.sh"
fi

[[ -f "$BIN" ]] || { echo "error: missing $BIN" >&2; exit 1; }

echo "==> preparing $HOST:$REMOTE_DIR"
ssh -i "$KEY" "$HOST" "mkdir -p '$REMOTE_DIR/image'"

if [[ "$MODE" == docker ]]; then
    echo "==> copying the binary and the compose file"
    scp -q -i "$KEY" "$BIN" "$HOST:$REMOTE_DIR/image/tayama-arm64"
    scp -q -i "$KEY" "$ROOT/scripts/Dockerfile.prebuilt" "$HOST:$REMOTE_DIR/image/Dockerfile"
    scp -q -i "$KEY" "$ROOT/compose.yaml" "$HOST:$REMOTE_DIR/compose.yaml"

    echo "==> building the image and restarting"
    ssh -i "$KEY" "$HOST" "
        set -e
        cd '$REMOTE_DIR'
        [ -e .env ] || ln -s tayama.env .env
        # Run the image built here, not the released one compose.yaml names.
        grep -q '^TAYAMA_IMAGE=' tayama.env || printf '\nTAYAMA_IMAGE=tayama\n' >> tayama.env
        # The same token must not connect twice.
        systemctl disable --now '$SERVICE' >/dev/null 2>&1 || true
        rm -f image/tayama
        docker build -q -t tayama image >/dev/null
        docker compose up -d --no-build
        docker image prune -f >/dev/null
        sleep 3
        docker compose ps --format '{{.Name}} {{.Status}}'
    "

    echo "==> recent log"
    ssh -i "$KEY" "$HOST" "cd '$REMOTE_DIR' && docker compose logs --no-log-prefix --tail 12" || true
    exit 0
fi

echo "==> copying to $HOST:$REMOTE_DIR/tayama.new"
scp -q -i "$KEY" "$BIN" "$HOST:$REMOTE_DIR/tayama.new"
scp -q -i "$KEY" "$ROOT/scripts/tayama.service" "$HOST:/etc/systemd/system/${SERVICE}.service"

echo "==> installing and restarting ${SERVICE}"
ssh -i "$KEY" "$HOST" "
    set -e
    chmod 755 '$REMOTE_DIR/tayama.new'
    if [ -f '$REMOTE_DIR/compose.yaml' ]; then
        (cd '$REMOTE_DIR' && docker compose down) >/dev/null 2>&1 || true
    fi
    systemctl stop '$SERVICE' 2>/dev/null || true
    mv '$REMOTE_DIR/tayama.new' '$REMOTE_DIR/tayama'
    systemctl daemon-reload
    systemctl enable '$SERVICE' >/dev/null 2>&1 || true
    systemctl start '$SERVICE'
    sleep 3
    systemctl is-active '$SERVICE'
"

echo "==> recent log"
ssh -i "$KEY" "$HOST" "journalctl -u '$SERVICE' -n 12 --no-pager" || true
