#!/usr/bin/env bash
set -euo pipefail

# Build RPM packages for xuche into dist/rpm/ using packaging/rpm/xuche.spec.
# Works offline when crates are already cached in CARGO_HOME (e.g. ~/.cargo).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
SPEC_FILE="${REPO_ROOT}/packaging/rpm/xuche.spec"

if ! command -v rpmbuild >/dev/null 2>&1; then
    echo "error: rpmbuild not found (install rpm-build)" >&2
    exit 1
fi

VERSION="$(awk -F'"' '/^version = / { print $2; exit }' "${REPO_ROOT}/Cargo.toml")"
OUT_DIR="${OUT_DIR:-${REPO_ROOT}/dist/rpm}"
TOPDIR="$(mktemp -d "${TMPDIR:-/tmp}/xuche-rpmbuild.XXXXXX")"
trap 'rm -rf "${TOPDIR}"' EXIT

mkdir -p "${TOPDIR}"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS,TMP} "${OUT_DIR}"
cp "${SPEC_FILE}" "${TOPDIR}/SPECS/xuche.spec"

TARBALL="${TOPDIR}/SOURCES/xuche-${VERSION}.tar.gz"
tar -C "${REPO_ROOT}" \
    --exclude='./.git' \
    --exclude='./target' \
    --exclude='./dist' \
    --exclude='./reference' \
    --exclude='./frontends/*/build' \
    --exclude='./frontends/*/build-pkg' \
    --exclude='__pycache__' \
    --exclude='*.pyc' \
    --transform "s|^\.|xuche-${VERSION}|" \
    -czf "${TARBALL}" .

RPMBUILD_ARGS=(
    --define "_topdir ${TOPDIR}"
    --define "_tmppath ${TOPDIR}/TMP"
    --define "_cargo_flags ${CARGO_FLAGS:---release --offline --locked}"
    --define "_cargo_target_dir ${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
)

# Developer hosts using rustup provide cargo/rustc outside RPM db.
if ! rpm -q --whatprovides cargo >/dev/null 2>&1 && command -v cargo >/dev/null 2>&1; then
    RPMBUILD_ARGS+=(--without rpm_rust_dep)
fi

# Ensure rustup cargo is on PATH inside rpmbuild's shell.
if [ -d "${HOME}/.cargo/bin" ]; then
    export PATH="${HOME}/.cargo/bin:${PATH}"
fi

rpmbuild -bb "${RPMBUILD_ARGS[@]}" "${TOPDIR}/SPECS/xuche.spec"

rm -f "${OUT_DIR}"/*.rpm
find "${TOPDIR}/RPMS" -type f -name '*.rpm' -exec cp -v {} "${OUT_DIR}/" \;
echo "RPM packages written to ${OUT_DIR}:"
ls -lh "${OUT_DIR}"/*.rpm
