# yoga-slim7x-usb4-rs

> 作者：由 Gemini4neon 编写

基于 [birkskyum/yoga-slim7x-usb4](https://github.com/birkskyum/yoga-slim7x-usb4) 最新实验分支（`experiments/el1-pci0` 与 `experiments/omarchy1` 补丁 0001–0015）重写的 **Rust for Linux (`#![no_std]`)** 内核驱动核心实现与离线验证套件，面向 Lenovo Yoga Slim 7x (83ED, Snapdragon X1E80100) 的 USB4 Router 0。

## 模块与原仓库 C 补丁映射

| Rust 模块 | 对应原仓库源码 / 补丁 | 核心职责 |
|---|---|---|
| `src/pci0_mem.rs` | `experiments/el1-pci0/.../x1-pci0-mem.h` | PCI0 Outbound ATU Region 1（256 MiB 1:1 窗口）别名检测、单次使能与 5×10ms 轮询 |
| `src/imsi_policy.rs` | `experiments/el1-pci0/.../x1-imsi-policy.c` | PARF `0x22c` 仅使能 `PARF_INT_MSI_DEV_0_7`、保留 `LINK_UP`、全局 SPI 167 空闲校验、MSI 目标与 BAR 窗口防重叠 |
| `src/imsi.rs` | `experiments/el1-pci0/.../x1-imsi.c` | DWC iMSI-RX 8 组 SPI (`655,657,664,668,348,349,351,702`) 准入、封闭 devres 组、三阶段退役 (`stop_retained` → `release_stopped` → `retire_context`) |
| `src/gdsc.rs` | `experiments/omarchy1/patches/0010`–`0013` | `gcc_usb4_0_gdsc` 上电状态位检查；掉电前迁移 4 路 PHY 时钟选择器（`sys/dp0/dp1→0`, `p2rr2p→2`），消费者占用返回 `EBUSY`，失败回滚 |
| `src/pcie.rs` | `qcom-usb4-x1-pcie.c`、`root-port-fixup.c` | QCOM `17cb:0111` 根端口早期 `no_msi` 修复、单调 `config_fenced`、热拔盘防 SError (`mark_pulled`)、`GCC_PCIE_0_TUNNEL_BCR` 释放 |
| `src/host.rs` | `qcom-usb4-x1-host.c`（补丁 0001–0015） | 0001 漏读 e-marker 重插重装（30s/16 次）、0002 `inventory any`、0004 CM 队列 5s 排空、0007–0015 空闲/Eject/热拔盘统一释放 11 路路由复位与隧道 BCR |
| `src/kernel_module.rs` | Rust for Linux (`CONFIG_RUST=y`) | Linux 6.15+ / 7.x `kernel::module!`、`platform::Driver` 与 `of_device_table!` 胶水层 |

## 本地离线测试

无外部依赖，直接运行：

```sh
cargo test
```

## 内核树集成（Linux 6.15+ / 7.x + `CONFIG_RUST=y`）

1. 将本目录放入内核树 `drivers/thunderbolt/yoga_x1_rs/`，并在上级 `Kconfig` / `Makefile` 中引用。
2. 启用 `CONFIG_RUST=y` 与 `CONFIG_USB4_QCOM_X1_YOGA_RS=m`。
3. 需配合上游/实验的 Qualcomm GCC `x1_gcc_usb4_*` 导出符号、DesignWare PCIe `dw_pcie_msi_*` 及设备树节点 `/soc@0/pcie-imsi@400000000`、`pcie0-interrupts.dtsi` 使用。
