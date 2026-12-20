#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Read-only hardware diagnostics; writes a report to stdout only.
set -u
section() { printf '\n=== %s ===\n' "$1"; }
run() { "$@" 2>&1 || printf '[command unavailable or failed: %s]\n' "$1"; }
section "Kernel"; run uname -a
section "DT compatible"; tr '\0' '\n' </proc/device-tree/compatible 2>/dev/null || true
section "DT model"; tr '\0' '\n' </proc/device-tree/model 2>/dev/null || true
section "Firmware"; ls -l /lib/firmware/qcom/x1e80100/usb4.bin* 2>/dev/null || true
section "USB4 platform devices"
for d in /sys/bus/platform/devices/*usb4*; do
    [[ -e "$d" ]] || continue
    printf '%s: ' "$d"; readlink "$d/driver" || true
done
section "Thunderbolt"; run ls -l /sys/bus/thunderbolt/devices
section "PCIe"; run lspci -nnk
section "USB"; run lsusb -t
section "Block devices"; run lsblk -o NAME,TYPE,TRAN,SIZE,RO,MOUNTPOINTS
section "Relevant kernel messages"
dmesg 2>&1 | grep -Ei 'usb4|thunderbolt|qcusb4|qmp|pcie|nvme|iommu|smmu|gdsc|SError|Type-C|permission denied|operation not permitted' | tail -n 500 || true
