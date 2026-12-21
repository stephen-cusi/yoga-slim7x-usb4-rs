#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Compile/link the mixed C/Rust Qualcomm driver in a pinned ARM64 kernel.
# Never install or load this object. Use a separate source tree from C-only CI.
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
SRC="$ROOT/linux-uwu-next-rust"
OUT="$ROOT/build-router0-rust-check"
[[ $(uname -m) == aarch64 ]] || { echo "Native ARM64 required" >&2; exit 1; }
# Fresh checkout required; never silently overwrite a changed tree.
[[ ! -e "$SRC" && ! -e "$OUT" ]] || { echo "Use fresh source/output directories" >&2; exit 1; }
bash "$ROOT/scripts/prepare-kernel.sh" "$SRC"
git -C "$SRC" apply --check "$ROOT/patches/0003-qcom-rust-guards.patch"
git -C "$SRC" apply "$ROOT/patches/0003-qcom-rust-guards.patch"
TB="$SRC/drivers/thunderbolt"
install -m 644 "$ROOT/kernel/qcom_rust.rs" "$TB/qcom_rust.rs"
mkdir -p "$TB/yoga_rust"
for file in error firmware kernel_abi; do
    install -m 644 "$ROOT/src/$file.rs" "$TB/yoga_rust/$file.rs"
done

mkdir -p "$OUT"
export LIBCLANG_PATH=${LIBCLANG_PATH:-/usr/lib/llvm-18/lib}
KMAKE=(make -C "$SRC" O="$OUT" ARCH=arm64 LLVM=-18)
"${KMAKE[@]}" rustavailable
"${KMAKE[@]}" defconfig
"$SRC/scripts/config" --file "$OUT/.config" \
    --enable ARCH_QCOM --enable RUST --module USB4 --module USB4_QCOM \
    --enable USB4_QCOM_RUST_GUARDS --disable PCIE_QCOM_USB4 \
    --disable USB4_DEBUGFS_WRITE --disable USB4_DMA_TEST --disable USB4_STREAM \
    --disable RUST_INLINE_HELPERS --disable MODVERSIONS --disable CFI \
    --enable LTO_NONE --disable LTO_CLANG_THIN --disable LTO_CLANG_FULL \
    --disable DEBUG_INFO_BTF
"${KMAKE[@]}" olddefconfig
grep -qx 'CONFIG_RUST=y' "$OUT/.config"
grep -qx 'CONFIG_USB4_QCOM=m' "$OUT/.config"
grep -qx 'CONFIG_USB4_QCOM_RUST_GUARDS=y' "$OUT/.config"
grep -qx '# CONFIG_PCIE_QCOM_USB4 is not set' "$OUT/.config"
"${KMAKE[@]}" -j"${JOBS:-4}" prepare
"${KMAKE[@]}" -j"${JOBS:-4}" drivers/thunderbolt/thunderbolt_qcom.o
OBJ="$OUT/drivers/thunderbolt"
for file in qcom.o qcom_rust.o thunderbolt_qcom.o; do test -s "$OBJ/$file"; done
# The C object must actually call the Rust symbols; they must be defined in
# Rust and resolved in the final relocatable (not modpost or full vmlinux).
llvm-nm-18 -u "$OBJ/qcom.o" > "$OUT/c-undefined.txt"
llvm-nm-18 --defined-only "$OBJ/qcom_rust.o" > "$OUT/rust-defined.txt"
llvm-nm-18 --defined-only "$OBJ/thunderbolt_qcom.o" > "$OUT/mixed-defined.txt"
llvm-nm-18 -u "$OBJ/thunderbolt_qcom.o" > "$OUT/mixed-undefined.txt"
for symbol in qcom_yoga_rust_check_firmware qcom_yoga_rust_ring_size qcom_yoga_rust_ring_pending; do
    grep -E "[[:space:]]U[[:space:]]+${symbol}$" "$OUT/c-undefined.txt"
    grep -E "[[:space:]][Tt][[:space:]]+${symbol}$" "$OUT/rust-defined.txt"
    grep -E "[[:space:]][Tt][[:space:]]+${symbol}$" "$OUT/mixed-defined.txt"
    if grep -Eq "[[:space:]]U[[:space:]]+${symbol}$" "$OUT/mixed-undefined.txt"; then
        echo "Unresolved Rust symbol: $symbol" >&2; exit 1
    fi
done
echo "C-to-Rust guards compiled and linked into thunderbolt_qcom.o; no module load or hardware test."
