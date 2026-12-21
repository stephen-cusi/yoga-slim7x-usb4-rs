# alpha.3：Rust 内核接口第一步（无实机）

目标不变：固定 Val Packett 内核 b97bcfe6f197f8b796f26c2c7fffd94893807fe0，
Yoga Slim 7x 83ED，X1E-78-100 SKU / Linux X1E80100 Hamoa compatible。

## 真实接口，而非另一个模拟驱动

patches/0003-qcom-rust-guards.patch 位于已有两个 C 补丁之上。
仅在明确启用 CONFIG_USB4_QCOM_RUST_GUARDS（默认 n）时，构建
qcom_rust.o 并加入 thunderbolt_qcom 的复合目标。
普通 build-kernel.sh 仍不启用 Rust；本补丁只由 check-kernel-rust.sh
在独立的 CI checkout 中应用。没有注册第二个驱动，没有新增符号导出。

| Rust C ABI | C 调用位置 | 职责 |
|---|---|---|
| qcom_yoga_rust_check_firmware | qcom_usb4_load_firmware | Yoga 板级匹配后，C 上传前检查结构及内存边界、重叠和记录数量 |
| qcom_yoga_rust_ring_size | qcom_usb4_fw_event_ring_valid | 校验 uC RAM 偏移、环大小、entry size 和缓冲区限制 |
| qcom_yoga_rust_ring_pending | qcom_usb4_fw_irq_thread | 双游标范围与回绕计算 |

C 继续持有 request_firmware_direct 获取的不可变缓冲区、全部设备和电源资源、
IRQ、NHI、DMA、MMIO。Rust 从 C 借用固件仅在同步函数调用期间有效；
IRQ 两个函数只收整数，无堆分配、无锁、无 MMIO 和休眠。
sizeof 由 C 传入，不在 Rust 硬编码 ABI 或 PHY mode 数字。
固件检查不做真实 SHA256（没有独立可信摘要）；
此入口不取代 Linux request_firmware_direct 的信任机制，实际写入仍由
经过两遍结构校验的 C 路径执行。Rust 额外的 64 记录上限、禁止重叠是
实验政策，不代表所有官方固件都已验证。非 Yoga 不执行额外固件政策。

C-only 分支也修复了 SRAM 范围减法下溢（先验证长度再相减）
以及旧事件游标上界检查。事件环和游标 Rust 逻辑对所有启用此选项
的 Qualcomm 控制器生效，仍只在固定实验内核中构建。

## CI 验证边界

- Cargo x86_64/ARM64 单元测试含 C ABI 参数、坏固件、环边界及回绕。
- 原有 C 参考组件与 Yoga DTB 编译。
- 新 ARM64 CI 采用 Linux Kbuild + CONFIG_RUST=y，生成 qcom.o、
  qcom_rust.o、thunderbolt_qcom.o；llvm-nm 校验 C 引用、Rust 定义及
  三个符号在复合对象中已解析。不是完整 module modpost 或 vmlinux 链接。
- 禁用 PCIe RC、debugfs 写、DMA test 与 USB4 stream。RFC gate 不等于禁止 DMA。
- 不生成可部署镜像，不实机加载。旧 kernel_module.rs 不进入 Cargo/Kbuild，
  其不完整的 FFI 保留历史参考，禁止构建，不要视为可用接口。
- 下一步待迁移：连接管理器状态、Type-C 事件代次、PM/PHY 生命周期、
  真实 teardown receipt 与 IRQ/DMA 所有权。现有 Router/PortGate 尚未接线。
