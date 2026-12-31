#!/usr/bin/env bash
# Isolated local test helper for the Qt6 my-ime QPlatformInputContext plugin.
# Never modifies /usr, /etc, or user desktop configuration.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PLUGIN_ROOT="${SCRIPT_DIR}/build"
PLUGIN_SO="${PLUGIN_ROOT}/platforminputcontexts/libmyimeplatforminputcontextplugin.so"

usage() {
    cat <<EOF
Usage:
  $0 <qt6-command...>   Run a Qt6 app (e.g. kwrite) with isolated QT_PLUGIN_PATH & QT_IM_MODULE=my-ime
  $0                    Print manual test command

Prerequisites:
  1. Start daemon: ./target/release/my-ime-daemon
  2. Build FFI:    cargo build --release -p client-sdk-ffi
  3. Build Qt6:    cmake -S frontends/qt -B frontends/qt/build && cmake --build frontends/qt/build
EOF
}

if [ "${1:-}" = "-h" ] || [ "${1:-}" = "--help" ]; then
    usage
    exit 0
fi

if [ ! -f "${PLUGIN_SO}" ]; then
    echo "Error: ${PLUGIN_SO} not found." >&2
    echo "Run: cmake -S frontends/qt -B frontends/qt/build && cmake --build frontends/qt/build" >&2
    exit 1
fi

if [ $# -eq 0 ]; then
    echo "Qt6 plugin ready: ${PLUGIN_SO}"
    echo "Run Qt6 app:"
    echo "  QT_PLUGIN_PATH=${PLUGIN_ROOT}\${QT_PLUGIN_PATH:+:\$QT_PLUGIN_PATH} QT_IM_MODULE=my-ime QT_IM_MODULES=my-ime kwrite"
    exit 0
fi

COMBINED_PLUGIN_PATH="${PLUGIN_ROOT}${QT_PLUGIN_PATH:+:${QT_PLUGIN_PATH}}"
exec env \
    QT_PLUGIN_PATH="${COMBINED_PLUGIN_PATH}" \
    QT_IM_MODULE=my-ime \
    QT_IM_MODULES=my-ime \
    "$@"
