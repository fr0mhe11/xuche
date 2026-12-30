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
#          MY_IME_LOG=stderr ./target/debug/my-ime-wayland
#        (or force v2: MY_IME_WAYLAND_PROTOCOL=v2 MY_IME_LOG=stderr ./target/debug/my-ime-wayland)
#      - On KDE Plasma Wayland (zwp_input_method_v1):
#          KWin launches the selected Virtual Keyboard from ~/.local/share/applications/my-ime-kde.desktop
#          (see scripts/my-ime-kde.desktop). Check /tmp/my-ime-wayland.log for live logs.
#        (or force v1: MY_IME_WAYLAND_PROTOCOL=v1 MY_IME_LOG=/tmp/my-ime-wayland.log ./target/debug/my-ime-wayland)

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SOCKET_DIR="${MY_IME_SOCKET_DIR:-${XDG_RUNTIME_DIR:-/tmp}/my-ime}"

echo "[run-dev] building workspace..."
cargo build --manifest-path "${ROOT_DIR}/Cargo.toml" --workspace

echo "[run-dev] starting my-ime-daemon (socket dir: ${SOCKET_DIR})"
"${ROOT_DIR}/target/debug/my-ime-daemon" --socket-dir "${SOCKET_DIR}" &
DAEMON_PID=$!

cleanup() {
    echo ""
    echo "[run-dev] stopping my-ime-daemon (pid=${DAEMON_PID})..."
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

echo "[run-dev] attaching my-ime-output-cli (Ctrl+C to stop)..."
"${ROOT_DIR}/target/debug/my-ime-output-cli" --socket-dir "${SOCKET_DIR}"
