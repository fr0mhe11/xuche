#!/usr/bin/env bash
# Local development helper for testing M1+M2 (daemon + output-cli + frontend-wayland).
#
# Usage:
#   1. Build everything:
#        cargo build --workspace
#
#   2. Run daemon + live output watcher in this terminal:
#        ./scripts/run-dev.sh
#
#   3. Start Wayland frontend:
#      - On wlroots / Hyprland / Sway (zwp_input_method_v2):
#          XUCHE_LOG=stderr ./target/debug/xuche-wayland
#        (or force v2: XUCHE_WAYLAND_PROTOCOL=v2 XUCHE_LOG=stderr ./target/debug/xuche-wayland)
#      - On KDE Plasma Wayland (zwp_input_method_v1):
#          KWin launches the selected Virtual Keyboard from ~/.local/share/applications/xuche-kde.desktop
#          (see scripts/xuche-kde.desktop). Check /tmp/xuche-wayland.log for live logs.
#        (or force v1: XUCHE_WAYLAND_PROTOCOL=v1 XUCHE_LOG=/tmp/xuche-wayland.log ./target/debug/xuche-wayland)

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SOCKET_DIR="${XUCHE_SOCKET_DIR:-${XDG_RUNTIME_DIR:-/tmp}/xuche}"

echo "[run-dev] building workspace..."
cargo build --manifest-path "${ROOT_DIR}/Cargo.toml" --workspace

echo "[run-dev] starting xuche-daemon (socket dir: ${SOCKET_DIR})"
"${ROOT_DIR}/target/debug/xuche-daemon" --socket-dir "${SOCKET_DIR}" &
DAEMON_PID=$!

cleanup() {
    echo ""
    echo "[run-dev] stopping xuche-daemon (pid=${DAEMON_PID})..."
    kill -TERM "${DAEMON_PID}" 2>/dev/null || true
    wait "${DAEMON_PID}" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

# Wait briefly for events.sock to appear before attaching output-cli.
for _ in $(seq 1 50); do
    if [[ -S "${SOCKET_DIR}/events.sock" ]]; then
        break
    fi
    sleep 0.05
done

echo "[run-dev] attaching xuche-output-cli (Ctrl+C to stop)..."
"${ROOT_DIR}/target/debug/xuche-output-cli" --socket-dir "${SOCKET_DIR}"
