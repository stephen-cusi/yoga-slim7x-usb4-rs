# yoga-slim7x-usb4-rs

## v0.2.0-alpha.3 / stage 1 (experimental)

This branch is **not a deployable Rust kernel module**. Alpha.3 adds an optional
mixed C/Rust Kbuild integration for firmware and IRQ event ring guards; see
[内核接口集成](docs/kernel-rust-integration-zh.md). The C reference driver still owns hardware. The legacy kernel glue
below is a prototype with incomplete HAL bindings. Do not load it on hardware.

* `src/router.rs`: standalone Rust router transition policy with failure handling.
* `src/firmware.rs`: bounded, non-overlapping records and a caller-provided
  trusted SHA-256 digest before exposing validated data to an uploader.
* `src/kernel_abi.rs`: three C ABI guards used in the real C reference driver when explicitly enabled.
* `src/handoff.rs`: ticketed Router0 admission, USB/DP drain receipts and
  quarantine on incomplete teardown; offline policy only.
* `patches/0002-qcom-validate-firmware-before-upload.patch`: two-pass
  structural validation in the pinned C reference driver.
* `scripts/check-kernel.sh`: ARM64 compile-only smoke test for the C reference
  objects and Yoga DTB; not a bootable image or a Rust module build.
* `patches/0001-yoga-router0-bringup.patch`: single-port C reference-driver
  bring-up against pinned Val Packett kernel, with protocol tunnels gated.
* `scripts/prepare-kernel.sh`, `scripts/build-kernel.sh`: reproducible native
  ARM64 test kernel preparation/build, **without installation**.
* `scripts/collect-logs.sh`: read-only diagnostic collection.

See [跨系统参考与离线开发记录](docs/mac-usb4-offline-zh.md) and [中文实机测试指南](docs/stage1-testing-zh.md). NVMe I/O is explicitly
**not enabled in stage 1**. No changes are made to the existing bootloader or
Windows partition. Do not install the old Rust glue described below.

## Legacy v0.1 implementation (historical notes)

> 作者：由 Gemini4neon 编写

基于 [birkskyum/yoga-slim7x-usb4](https://github.com/birkskyum/yoga-slim7x-usb4) 最新实验代码（`experiments/el1-pci0` 与 `experiments/omarchy1` 补丁 0001–0015）重写的完整 `#![no_std]` **Rust for Linux** 驱动实现，面向搭载最新高通 USB4 补丁（Konrad Dybcio QMP USB43DP PHY `PHY_MODE_USB4`/`TBT`、高通 GCC `gcc_usb4_0_gdsc` 与 Glymur/X1 栈）的 Linux 7.x 内核。

## 架构与模块映射

| Rust 模块 | 对应原仓库 / 上游补丁 | 核心职责 |
|---|---|---|
| `src/hal.rs` | 硬件抽象层（`#![no_std]`） | 统一封装 MMIO、IRQ、DWC iMSI-RX、Reset、QMP USB43DP PHY、PHY 时钟多路器、Runtime PM 与 Thunderbolt CM |
| `src/pci0_mem.rs` | `experiments/el1-pci0/.../x1-pci0-mem.h` | PCI0 Outbound ATU Region 1（256 MiB 1:1 窗口）别名检测、单次使能与 5×10ms 轮询 |
| `src/imsi_policy.rs` | `experiments/el1-pci0/.../x1-imsi-policy.c` | PARF `0x22c` 仅使能 `PARF_INT_MSI_DEV_0_7`、保留 `LINK_UP`、全局 SPI 167 空闲校验、MSI 目标与 BAR 窗口防重叠 |
| `src/imsi.rs` | `experiments/el1-pci0/.../x1-imsi.c` | DWC iMSI-RX 8 组 SPI (`655,657,664,668,348,349,351,702`) 准入、封闭 devres 组、三阶段退役（含 bank 回读失败仍解绑全部 8 路父中断、拒绝 `devres_release_group == 0`） |
| `src/gdsc.rs` | `experiments/omarchy1/patches/0010`–`0013` | `gcc_usb4_0_gdsc` 上电状态位检查；掉电前迁移 4 路 PHY 时钟选择器（`sys/dp0/dp1→0`, `p2rr2p→2`），消费者占用返回 `EBUSY`，失败回滚 |
| `src/pcie.rs` | `qcom-usb4-x1-pcie.c`、`root-port-fixup.c` | QCOM `17cb:0111` 根端口早期 `no_msi` 修复、单调 `config_fenced`、热拔盘防 SError (`mark_pulled`)、`GCC_PCIE_0_TUNNEL_BCR` 释放 |
| `src/host.rs` | `qcom-usb4-x1-host.c`（补丁 0001–0015） | 完整 fail-closed 所有权校验（`platform_owner_stopped` / `idle_platform_owner_stopped`）、漏读 e-marker 重装（0001）、`inventory any`（0002）、CM 5s 排空（0004）、`idle_retire_once` / `eject_retire_once` / `pulled_retire_once` 全链路与 `general_state` sysfs 格式化 |
| `src/kernel_module.rs` | Linux 7.x `CONFIG_RUST=y` | `kernel::module!`、`platform::Driver`、`OF_TABLE` 以及对接高通 GCC / QMP PHY / Reset / PM / IRQ / DWC MSI / TB CM 的 C FFI 与 HAL 适配器 |

## 本地离线验证

零外部依赖，直接运行：

```sh
cargo check --lib
cargo test
```

## 历史内核树编译说明（已禁用，不能部署）

1. 将本目录放入内核树 `drivers/thunderbolt/yoga_x1_rs/` 并启用 `CONFIG_RUST=y`、`CONFIG_USB4_QCOM_X1_YOGA_RS=m`，或使用外部模块编译：
   ```sh
   make KDIR=/path/to/linux-7.x ARCH=arm64 CROSS_COMPILE=aarch64-linux-gnu-
   ```
2. 需配合设备树节点 `/soc@0/pcie-imsi@400000000`（`pcie0-interrupts.dtsi`）、高通 GCC 导出的 `x1_gcc_usb4_*` 符号及 QMP USB43DP PHY 补丁一起构建。
