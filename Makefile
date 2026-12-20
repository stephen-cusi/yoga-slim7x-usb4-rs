# SPDX-License-Identifier: GPL-2.0-only
# Out-of-tree Kbuild wrapper for Linux 7.x with CONFIG_RUST=y and Qualcomm USB4 patches.
# Usage: make KDIR=/path/to/linux-7.x ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu-

KDIR ?= /lib/modules/$(shell uname -r)/build

all:
	@echo "No deployable Rust module in stage 1; use make test or scripts/build-kernel.sh."
	@false

clean:
	$(MAKE) -C $(KDIR) M=$(CURDIR) clean

test:
	cargo check --lib
	cargo test
