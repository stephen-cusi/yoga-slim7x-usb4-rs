#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
set -euo pipefail
ROOT=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
SRC=${1:-"$ROOT/linux-uwu-next"}
BASE=b97bcfe6f197f8b796f26c2c7fffd94893807fe0
PATCHES=(
    "$ROOT/patches/0001-yoga-router0-bringup.patch"
    "$ROOT/patches/0002-qcom-validate-firmware-before-upload.patch"
)

if [[ ! -d "$SRC/.git" ]]; then
    if [[ -e "$SRC" ]]; then
        echo "Refusing to overwrite existing path: $SRC" >&2; exit 1
    fi
    git init "$SRC"
    git -C "$SRC" remote add origin https://github.com/valpackett/linux-qclaptops.git
    git -C "$SRC" fetch --depth=1 origin "$BASE"
    git -C "$SRC" checkout --detach FETCH_HEAD
fi
[[ $(git -C "$SRC" rev-parse HEAD) == "$BASE" ]] || {
    echo "Wrong kernel revision; expected $BASE" >&2; exit 1;
}
if git -C "$SRC" apply --reverse --check "${PATCHES[@]}" 2>/dev/null; then
    echo "Patch already applied."
else
    [[ -z $(git -C "$SRC" status --porcelain) ]] || {
        echo "Kernel checkout is dirty. Refusing to modify it." >&2; exit 1;
    }
    git -C "$SRC" apply --check "${PATCHES[@]}"
    git -C "$SRC" apply "${PATCHES[@]}"
fi
echo "Prepared $SRC (native Qualcomm C router, PCIe disabled)."
