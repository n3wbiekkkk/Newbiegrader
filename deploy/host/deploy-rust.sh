#!/usr/bin/env bash
# Build Linux x86_64 Rust binaries and deploy or roll back on a host.
# Usage:
#   ./deploy/host/deploy-rust.sh [ssh-host]
#   ./deploy/host/deploy-rust.sh --rollback <release-dir-name> [ssh-host]
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
BINARIES=(
  newbie-api
  newbie-worker
  newbie-grader
  newbie-alert
  newbie-discord-presence
  newbie-fleet-snapshot
)

ROLLBACK_DIR=""
HOST="newbie"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --rollback)
      ROLLBACK_DIR="${2:-}"
      [[ -n "$ROLLBACK_DIR" ]] || { echo "missing release directory for --rollback" >&2; exit 2; }
      shift 2
      ;;
    -h|--help)
      sed -n '2,6p' "$0"
      exit 0
      ;;
    *)
      HOST="$1"
      shift
      ;;
  esac
done

restart_and_verify() {
  local host="$1"
  ssh "$host" 'sudo bash -se' <<'REMOTE'
set -euo pipefail
systemctl daemon-reload
systemctl restart newbiegrader-api.service
mapfile -t workers < <(systemctl list-unit-files "newbiegrader-worker@*.service" --no-legend | awk '$2 == "enabled" {print $1}')
for w in "${workers[@]}"; do
  systemctl restart "$w"
done
if systemctl is-enabled --quiet newbiegrader-discord-presence.service 2>/dev/null; then
  systemctl restart newbiegrader-discord-presence.service
fi

for _ in $(seq 1 30); do
  if curl -fsS http://127.0.0.1:8000/api/health >/dev/null 2>&1; then
    break
  fi
  sleep 0.5
done
curl -fsS http://127.0.0.1:8000/api/health
echo
set -a
. /etc/newbiegrader/host.env
set +a
if [[ -x /opt/newbiegrader/rust-current/newbie-alert ]]; then
  /opt/newbiegrader/rust-current/newbie-alert --check-only
fi
REMOTE
}

if [[ -n "$ROLLBACK_DIR" ]]; then
  ssh "$HOST" "sudo ln -sfn /opt/newbiegrader/releases/$(basename "$ROLLBACK_DIR") /opt/newbiegrader/rust-current"
  restart_and_verify "$HOST"
  echo "Rolled back rust-current on $HOST to $ROLLBACK_DIR"
  exit 0
fi

STAMP="rust-$(date +%Y%m%d-%H%M%S)"
echo "Cross-compiling Rust release binaries for x86_64-unknown-linux-gnu..."
docker run --rm \
  -v "$ROOT_DIR/rust:/work" \
  -w /work \
  -e CARGO_TARGET_DIR=/work/target-linux \
  -e CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
  -e CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
  rust:1-bookworm \
  sh -c "if [ \"\$(uname -m)\" != x86_64 ]; then apt-get update && apt-get install -y --no-install-recommends gcc-x86-64-linux-gnu libc6-dev-amd64-cross && rustup target add x86_64-unknown-linux-gnu; fi && cargo test --workspace && cargo build --workspace --release --target x86_64-unknown-linux-gnu"

REL_OUT="$ROOT_DIR/rust/target-linux/x86_64-unknown-linux-gnu/release"
STAGE_TMP="/tmp/$STAMP"

ssh "$HOST" "rm -rf '$STAGE_TMP' && mkdir -p '$STAGE_TMP'"
FILES=()
for bin in "${BINARIES[@]}"; do
  FILES+=("$REL_OUT/$bin")
done
scp "${FILES[@]}" "$HOST:$STAGE_TMP/"

ssh "$HOST" "sudo bash -se" <<REMOTE
set -euo pipefail
TARGET_DIR="/opt/newbiegrader/releases/$STAMP"
install -d -m 0755 -o root -g root "\$TARGET_DIR"
for bin in ${BINARIES[*]}; do
  install -m 0755 -o root -g root "$STAGE_TMP/\$bin" "\$TARGET_DIR/\$bin"
done
rm -rf "$STAGE_TMP"
"\$TARGET_DIR/newbie-grader" --verify-network-filter
ln -sfn "\$TARGET_DIR" /opt/newbiegrader/rust-current
REMOTE

restart_and_verify "$HOST"
echo "Deployed $STAMP to $HOST"
