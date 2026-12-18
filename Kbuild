# SPDX-License-Identifier: GPL-2.0-only
# Kbuild integration for Rust-for-Linux (Linux 6.15+ / 7.x, CONFIG_RUST=y)
# Place under drivers/thunderbolt/yoga_x1_rs/ or build out-of-tree against KDIR.

obj-$(CONFIG_USB4_QCOM_X1_YOGA_RS) += yoga_slim7x_usb4.o

# Pass --cfg kernel so src/lib.rs activates the Rust-for-Linux kernel::* glue.
CFLAGS_yoga_slim7x_usb4.o :=
RUSTFLAGS_yoga_slim7x_usb4.o := --cfg kernel
