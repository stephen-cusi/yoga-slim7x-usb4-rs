#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Builds only, never installs or touches the bootloader.
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
SRC=${1:-"$ROOT/linux-uwu-next"}
OUT=${2:-"$ROOT/build-router0"}
CONFIG=${3:-}
[[ $(uname -m) == aarch64 ]] || {
    echo "Run on ARM64 Linux; cross compilation is not automated." >&2; exit 1;
}
for cmd in make gcc flex bison bc openssl perl python3 git; do
    command -v "$cmd" >/dev/null || { echo "Missing: $cmd" >&2; exit 1; }
done
bash "$ROOT/scripts/prepare-kernel.sh" "$SRC"
SRC=$(realpath "$SRC")
mkdir -p "$OUT"
OUT=$(realpath "$OUT")
[[ "$OUT" != "$SRC" ]] || { echo "Use out-of-tree build output" >&2; exit 1; }
if [[ -n "$CONFIG" ]]; then
    cp -- "$CONFIG" "$OUT/.config"
elif [[ ! -f "$OUT/.config" ]]; then
    if [[ -r /proc/config.gz ]]; then
        zcat /proc/config.gz > "$OUT/.config"
    elif [[ -r /boot/config-$(uname -r) ]]; then
        cp "/boot/config-$(uname -r)" "$OUT/.config"
    else
        echo "Provide a working ARM64 distro config as argument 3" >&2; exit 1
    fi
fi
"$SRC/scripts/config" --file "$OUT/.config" \
    --enable ARCH_QCOM --module USB4 --module USB4_QCOM \
    --disable PCIE_QCOM_USB4 --disable RUST \
    --disable USB4_DEBUGFS_WRITE --disable USB4_DMA_TEST --disable USB4_STREAM \
    --disable LOCALVERSION_AUTO --set-str LOCALVERSION "-yoga-usb4-stage1" \
    --set-str SYSTEM_TRUSTED_KEYS "" --set-str SYSTEM_REVOCATION_KEYS ""
make -C "$SRC" O="$OUT" ARCH=arm64 olddefconfig
grep -qx 'CONFIG_USB4_QCOM=m' "$OUT/.config" || {
    echo "USB4_QCOM module unavailable in this configuration." >&2; exit 1;
}
grep -qx '# CONFIG_PCIE_QCOM_USB4 is not set' "$OUT/.config" || {
    echo "Unsafe profile: PCIe RC not disabled" >&2; exit 1;
}
make -C "$SRC" O="$OUT" ARCH=arm64 -j"${JOBS:-4}" Image modules dtbs
make -s -C "$SRC" O="$OUT" ARCH=arm64 kernelrelease > "$OUT/kernelrelease.txt"
test -s "$OUT/arch/arm64/boot/Image"
test -s "$OUT/arch/arm64/boot/dts/qcom/x1e80100-lenovo-yoga-slim7x.dtb"
echo "Build done, not installed. Output: $OUT"
cat "$OUT/kernelrelease.txt"
