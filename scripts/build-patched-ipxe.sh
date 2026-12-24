#!/usr/bin/env bash
set -euo pipefail

# Build the patched x86-64 UEFI iPXE loaders offered per client as "Boot file".
#
# packaging/ipxe/hold-transmitted-buffers.patch works around network firmware
# (seen with Realtek RTL8125) that reports a packet as sent before the adapter
# has read it. Without it, Windows hangs at the logo on such machines.
#
# Usage:
#   ./scripts/build-patched-ipxe.sh [--install [TFTP_ROOT]]
#
# --install copies the loaders and their shims to
# TFTP_ROOT/ipxe-2.0.0/txhold (default TFTP root: /srv/tftp).
# The loaders are unsigned: Secure Boot must be off on clients that use them.

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PATCH="${ROOT}/packaging/ipxe/hold-transmitted-buffers.patch"
SOURCE="${ROOT}/.cache/patched-ipxe"
OUT="${ROOT}/.cache/patched-ipxe-loaders"
IPXE_URL="https://github.com/ipxe/ipxe.git"
IPXE_TAG="v2.0.0"
IPXE_COMMIT="12798ec29aa8a64d8675c4378b99f5fe28447afb"
SHIM_HASH="5eecca2780bd49c900565e124516a1bd666ec5e012825f34991b6ba1ef2fa6cf"

INSTALL=0
TFTP_ROOT="/srv/tftp"
if [[ "${1:-}" == "--install" && $# -le 2 ]]; then
  INSTALL=1
  TFTP_ROOT="${2:-$TFTP_ROOT}"
elif [[ $# -gt 0 ]]; then
  echo "Usage: $0 [--install [TFTP_ROOT]]" >&2
  exit 2
fi

LOADERS="${TFTP_ROOT}/ipxe-2.0.0"
SHIM="${LOADERS}/x86_64-sb/snponly-shimx64.efi"
if [[ ${INSTALL} -eq 1 ]] && ! sha256sum --status -c <<<"${SHIM_HASH}  ${SHIM}"; then
  echo "Install the standard iPXE loaders first; ${SHIM} is missing or differs" >&2
  exit 1
fi

if [[ ! -d "${SOURCE}/.git" ]]; then
  git clone --quiet --depth 1 --branch "${IPXE_TAG}" "${IPXE_URL}" "${SOURCE}"
fi
git -C "${SOURCE}" checkout --quiet --force "${IPXE_COMMIT}"
git -C "${SOURCE}" clean -fdxq
git -C "${SOURCE}" apply "${PATCH}"

# iPXE 2.0.0 predates current compilers, whose new warnings are not errors.
make -C "${SOURCE}/src" -j"$(nproc)" NO_WERROR=1 \
  bin-x86_64-efi/snponly.efi bin-x86_64-efi/ipxe.efi

mkdir -p "${OUT}"
cp "${SOURCE}/src/bin-x86_64-efi/snponly.efi" "${SOURCE}/src/bin-x86_64-efi/ipxe.efi" "${OUT}/"
(cd "${OUT}" && sha256sum snponly.efi ipxe.efi | tee SHA256SUMS)

if [[ ${INSTALL} -eq 1 ]]; then
  DEST="${LOADERS}/txhold"
  sudo install -d -m 0755 "${DEST}"
  for name in snponly ipxe; do
    sudo install -m 0644 "${OUT}/${name}.efi" "${DEST}/${name}.efi"
    # The shim starts the iPXE binary it is named after.
    sudo install -m 0644 "${SHIM}" "${DEST}/${name}-shimx64.efi"
  done
  if command -v restorecon >/dev/null; then sudo restorecon -R "${DEST}"; fi
  echo "Installed the patched loaders in ${DEST}"
fi
