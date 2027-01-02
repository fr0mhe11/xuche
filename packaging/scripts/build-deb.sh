#!/usr/bin/env bash
set -euo pipefail

# Build Debian (.deb) packages for xuche into dist/deb/.
#
# - On Debian/Ubuntu with dpkg-buildpackage: builds canonical packages via debian/.
# - On non-Debian hosts (e.g., openSUSE/Fedora): stages via Makefile with Debian
#   multiarch LIBDIR and packs standard ar + control.tar.xz + data.tar.xz .deb
#   archives for verification (note: cross-distro binaries link host glibc/Qt/GTK;
#   build on target Debian/Ubuntu for distribution releases).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
OUT_DIR="${OUT_DIR:-${REPO_ROOT}/dist/deb}"
VERSION="$(awk -F'"' '/^version = / { print $2; exit }' "${REPO_ROOT}/Cargo.toml")"
DEB_REV="${DEB_REV:-1}"
FULL_VER="${VERSION}-${DEB_REV}"

mkdir -p "${OUT_DIR}"

if command -v dpkg-buildpackage >/dev/null 2>&1 && command -v dh >/dev/null 2>&1; then
    WORK_PARENT="$(mktemp -d "${TMPDIR:-/tmp}/xuche-debbuild.XXXXXX")"
    trap 'rm -rf "${WORK_PARENT}"' EXIT
    SRC_DIR="${WORK_PARENT}/xuche-${VERSION}"
    mkdir -p "${SRC_DIR}"
    tar -C "${REPO_ROOT}" \
        --exclude='./.git' \
        --exclude='./target' \
        --exclude='./dist' \
        --exclude='./reference' \
        --exclude='./frontends/*/build' \
        --exclude='./frontends/*/build-pkg' \
        --exclude='__pycache__' \
        --exclude='*.pyc' \
        -cf - . | tar -C "${SRC_DIR}" -xf -

    (
        cd "${SRC_DIR}"
        XUCHE_CARGO_FLAGS="${CARGO_FLAGS:---release --offline --locked}" \
            dpkg-buildpackage -us -uc -b
    )
    rm -f "${OUT_DIR}"/*.deb
    cp -v "${WORK_PARENT}"/*.deb "${OUT_DIR}/"
    echo "Debian packages built via dpkg-buildpackage in ${OUT_DIR}:"
    ls -lh "${OUT_DIR}"/*.deb
    exit 0
fi

# Fallback assembler using standard GNU ar + tar + xz (no dpkg-deb required).
for tool in ar tar xz make; do
    if ! command -v "${tool}" >/dev/null 2>&1; then
        echo "error: required tool '${tool}' not found" >&2
        exit 1
    fi
done

UNAME_M="$(uname -m)"
case "${UNAME_M}" in
    x86_64)
        DEB_ARCH="amd64"
        MULTIARCH="x86_64-linux-gnu"
        ;;
    aarch64)
        DEB_ARCH="arm64"
        MULTIARCH="aarch64-linux-gnu"
        ;;
    *)
        echo "error: unsupported architecture '${UNAME_M}'" >&2
        exit 1
        ;;
esac

echo "Note: dpkg-buildpackage not found; assembling .deb archives with ar+tar+xz (arch=${DEB_ARCH}, multiarch=${MULTIARCH})."

WORK="$(mktemp -d "${TMPDIR:-/tmp}/xuche-debpack.XXXXXX")"
trap 'rm -rf "${WORK}"' EXIT

STAGE="${WORK}/stage"
make -C "${REPO_ROOT}" \
    PREFIX=/usr \
    LIBDIR="/usr/lib/${MULTIARCH}" \
    CARGO_FLAGS="${CARGO_FLAGS:---release --offline --locked}" \
    XUCHE_SONAME=libxuche_client.so.0 \
    XUCHE_NO_RPATH=1 \
    build
make -C "${REPO_ROOT}" \
    DESTDIR="${STAGE}" \
    PREFIX=/usr \
    LIBDIR="/usr/lib/${MULTIARCH}" \
    install

pack_deb() {
    local pkg="$1"
    local arch="$2"
    local section="$3"
    local depends="$4"
    local recommends="$5"
    local summary="$6"
    local desc="$7"
    local install_file="${REPO_ROOT}/debian/${pkg}.install"

    local pkg_root="${WORK}/pkg-${pkg}"
    local data_dir="${pkg_root}/data"
    local ctrl_dir="${pkg_root}/control"
    mkdir -p "${data_dir}" "${ctrl_dir}"

    while IFS= read -r pattern; do
        [ -z "${pattern}" ] && continue
        shopt -s nullglob
        local matches=( "${STAGE}"/${pattern} )
        shopt -u nullglob
        if [ "${#matches[@]}" -eq 0 ]; then
            echo "error: pattern '${pattern}' matched nothing in stage for ${pkg}" >&2
            exit 1
        fi
        for src in "${matches[@]}"; do
            local rel="${src#${STAGE}/}"
            local dst="${data_dir}/${rel}"
            mkdir -p "$(dirname "${dst}")"
            cp -a "${src}" "${dst}"
        done
    done < "${install_file}"

    # Install copyright doc per Debian policy.
    mkdir -p "${data_dir}/usr/share/doc/${pkg}"
    install -m 0644 "${REPO_ROOT}/debian/copyright" "${data_dir}/usr/share/doc/${pkg}/copyright"

    local installed_kb
    installed_kb="$(du -sk "${data_dir}" | awk '{print $1}')"

    cat > "${ctrl_dir}/control" <<EOF
Package: ${pkg}
Source: xuche
Version: ${FULL_VER}
Architecture: ${arch}
Maintainer: xuche contributors <xuche@users.noreply.github.com>
Installed-Size: ${installed_kb}
Section: ${section}
Priority: optional
Homepage: https://github.com/fr0mhe11/xuche
EOF
    if [ -n "${depends}" ]; then
        echo "Depends: ${depends}" >> "${ctrl_dir}/control"
    fi
    if [ -n "${recommends}" ]; then
        echo "Recommends: ${recommends}" >> "${ctrl_dir}/control"
    fi
    cat >> "${ctrl_dir}/control" <<EOF
Description: ${summary}
 ${desc}
EOF

    for script in postinst postrm; do
        local src_script="${REPO_ROOT}/debian/${pkg}.${script}"
        if [ -f "${src_script}" ]; then
            sed '/^#DEBHELPER#$/d' "${src_script}" > "${ctrl_dir}/${script}"
            chmod 0755 "${ctrl_dir}/${script}"
        fi
    done

    (
        cd "${data_dir}"
        find . -type f -printf '%P\0' | sort -z | xargs -0 -r md5sum > "${ctrl_dir}/md5sums"
    )
    chmod 0644 "${ctrl_dir}/md5sums" "${ctrl_dir}/control"

    printf '2.0\n' > "${pkg_root}/debian-binary"
    # dpkg rejects POSIX/PAX ('x', type 120) extended headers; force GNU tar format.
    tar --format=gnu --numeric-owner --owner=0 --group=0 -C "${ctrl_dir}" -cJf "${pkg_root}/control.tar.xz" .
    tar --format=gnu --numeric-owner --owner=0 --group=0 -C "${data_dir}" -cJf "${pkg_root}/data.tar.xz" .

    local deb_path="${OUT_DIR}/${pkg}_${FULL_VER}_${arch}.deb"
    rm -f "${deb_path}"
    (
        cd "${pkg_root}"
        ar rcs "${deb_path}" debian-binary control.tar.xz data.tar.xz
    )
}

rm -f "${OUT_DIR}"/*.deb

pack_deb "xuche" "${DEB_ARCH}" "utils" \
    "libc6" \
    "xuche-gtk3 (= ${FULL_VER}), xuche-gtk4 (= ${FULL_VER}), xuche-qt6 (= ${FULL_VER}), xuche-settings (>= ${FULL_VER})" \
    "Modular Korean Hangul Input Method for Linux (core)" \
    "Modular, init-system-agnostic Korean Hangul input method written in Rust."

pack_deb "xuche-gtk3" "${DEB_ARCH}" "utils" \
    "xuche (= ${FULL_VER}), libgtk-3-0 | libgtk-3-0t64" \
    "" \
    "GTK3 input method module for xuche" \
    "Native GTK3 thin-client IM module (im-xuche.so) for xuche."

pack_deb "xuche-gtk4" "${DEB_ARCH}" "utils" \
    "xuche (= ${FULL_VER}), libgtk-4-1" \
    "" \
    "GTK4 input method module for xuche" \
    "Native GTK4 GIO thin-client IM module (libim-xuche.so) for xuche."

pack_deb "xuche-qt6" "${DEB_ARCH}" "utils" \
    "xuche (= ${FULL_VER}), libqt6gui6 | libqt6gui6t64" \
    "" \
    "Qt6 platform input context plugin for xuche" \
    "Native Qt6 QPlatformInputContext plugin for xuche."

pack_deb "xuche-settings" "all" "utils" \
    "xuche (>= ${FULL_VER}), python3, python3-gi, gir1.2-gtk-4.0, gir1.2-adw-1" \
    "" \
    "GTK4 + Libadwaita settings GUI for xuche" \
    "Graphical configuration tool (org.xuche.Settings) for xuche."

pack_deb "xuche-dev" "${DEB_ARCH}" "libdevel" \
    "xuche (= ${FULL_VER})" \
    "" \
    "Development headers and library symlink for libxuche_client" \
    "C-ABI header (xuche_client.h) and unversioned libxuche_client.so symlink."

echo "Debian packages written to ${OUT_DIR}:"
ls -lh "${OUT_DIR}"/*.deb
