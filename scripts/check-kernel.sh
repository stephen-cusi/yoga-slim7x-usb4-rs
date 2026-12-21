#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Offline ABI/compile smoke test; not a complete kernel or hardware test.
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
SRC="$ROOT/linux-uwu-next"
OUT="$ROOT/build-router0-check"
[[ $(uname -m) == aarch64 ]] || { echo "Native ARM64 required" >&2; exit 1; }
bash "$ROOT/scripts/prepare-kernel.sh" "$SRC"
mkdir -p "$OUT"
make -C "$SRC" O="$OUT" ARCH=arm64 defconfig
"$SRC/scripts/config" --file "$OUT/.config" \
    --enable ARCH_QCOM --module USB4 --module USB4_QCOM \
    --disable PCIE_QCOM_USB4 --disable RUST \
    --disable USB4_DEBUGFS_WRITE --disable USB4_DMA_TEST --disable USB4_STREAM
make -C "$SRC" O="$OUT" ARCH=arm64 olddefconfig
grep -qx 'CONFIG_USB4_QCOM=m' "$OUT/.config"
grep -qx '# CONFIG_PCIE_QCOM_USB4 is not set' "$OUT/.config"
make -C "$SRC" O="$OUT" ARCH=arm64 -j"${JOBS:-4}" \
    drivers/thunderbolt/qcom.o drivers/thunderbolt/tunnel.o \
    drivers/phy/qualcomm/phy-qcom-qmp-combo.o drivers/clk/qcom/gcc-x1e80100.o \
    qcom/x1e80100-lenovo-yoga-slim7x.dtb
for obj in drivers/thunderbolt/qcom.o drivers/thunderbolt/tunnel.o \
    drivers/phy/qualcomm/phy-qcom-qmp-combo.o drivers/clk/qcom/gcc-x1e80100.o \
    arch/arm64/boot/dts/qcom/x1e80100-lenovo-yoga-slim7x.dtb; do
    test -s "$OUT/$obj"
done
echo "Reference objects + DTB built; not linked, loaded or tested on hardware."
