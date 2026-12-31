#!/usr/bin/env bash
# Isolated local test helper for GTK3 & GTK4 my-ime IM modules.
# Never modifies /usr, /etc, or user desktop configuration; writes only to /tmp.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GTK3_SO="${SCRIPT_DIR}/build/gtk3/im-my-ime.so"
GTK4_DIR="${SCRIPT_DIR}/build/gtk4"
GTK4_SO="${GTK4_DIR}/libim-my-ime.so"
GTK3_CACHE="/tmp/my-ime-gtk3.immodules"

find_gtk3_query_bin() {
    if command -v gtk-query-immodules-3.0-64 >/dev/null 2>&1; then
        command -v gtk-query-immodules-3.0-64
    elif command -v gtk-query-immodules-3.0 >/dev/null 2>&1; then
        command -v gtk-query-immodules-3.0
    else
        return 1
    fi
}

generate_gtk3_cache() {
    if [ ! -f "${GTK3_SO}" ]; then
        echo "Error: ${GTK3_SO} not found. Run: make -C frontends/gtk gtk3" >&2
        exit 1
    fi
    local query_bin
    if ! query_bin="$(find_gtk3_query_bin)"; then
        echo "Error: neither gtk-query-immodules-3.0-64 nor gtk-query-immodules-3.0 found." >&2
        exit 1
    fi
    "${query_bin}" "${GTK3_SO}" > "${GTK3_CACHE}"
}

usage() {
    cat <<EOF
Usage:
  $0 --gtk3 <command...>   Generate ${GTK3_CACHE} and run a GTK3 app with GTK_IM_MODULE=my-ime
  $0 --gtk4 <command...>   Run a GTK4 app with GIO_EXTRA_MODULES=${GTK4_DIR} GTK_IM_MODULE=my-ime
  $0                       Generate ${GTK3_CACHE} (if built) and print manual test commands

Prerequisites:
  1. Start daemon: ./target/release/my-ime-daemon
  2. Build FFI:    cargo build --release -p client-sdk-ffi
  3. Build GTK:    make -C frontends/gtk
EOF
}

case "${1:-}" in
    -h|--help)
        usage
        ;;
    --gtk3)
        shift
        if [ $# -eq 0 ]; then
            usage >&2
            exit 1
        fi
        generate_gtk3_cache
        exec env GTK_IM_MODULE_FILE="${GTK3_CACHE}" GTK_IM_MODULE=my-ime "$@"
        ;;
    --gtk4)
        shift
        if [ $# -eq 0 ]; then
            usage >&2
            exit 1
        fi
        if [ ! -f "${GTK4_SO}" ]; then
            echo "Error: ${GTK4_SO} not found. Run: make -C frontends/gtk gtk4" >&2
            exit 1
        fi
        exec env GIO_EXTRA_MODULES="${GTK4_DIR}" GTK_IM_MODULE=my-ime "$@"
        ;;
    "")
        if [ -f "${GTK3_SO}" ]; then
            generate_gtk3_cache
            echo "Generated isolated GTK3 immodules cache: ${GTK3_CACHE}"
            echo "Run GTK3 app:"
            echo "  GTK_IM_MODULE_FILE=${GTK3_CACHE} GTK_IM_MODULE=my-ime <gtk3-app>"
        fi
        if [ -f "${GTK4_SO}" ]; then
            echo "Run GTK4 app:"
            echo "  GIO_EXTRA_MODULES=${GTK4_DIR} GTK_IM_MODULE=my-ime <gtk4-app>"
        fi
        ;;
    *)
        usage >&2
        exit 1
        ;;
esac
