# v0.2-alpha.2：跨系统参考和离线验证

目标：Lenovo Yoga Slim 7x 2024 / 14Q8X9 / 83ED，零售 SKU X1E-78-100，
Linux 平台 compatible 为 lenovo,yoga-slim7x + qcom,x1e80100 (Hamoa)。
工程机主板版本、固件、电源轨仍未知。当前无实机可用，不做部署，不启用 PCIe。
这不是可用 Rust 内核驱动，旧 Kbuild 继续禁止构建。

## 证据和版本

* [macOS 参考项目（固定提交）](https://github.com/sqlsec/Snapdragon-Hackintosh/tree/c0d3d9870e02ab16f64d8cd9a497426002b2ec89)
* [12 月 20 日测试报告](https://github.com/sqlsec/Snapdragon-Hackintosh/blob/c0d3d9870e02ab16f64d8cd9a497426002b2ec89/docs/en/benchmarks.md)
* [USB4 驱动目录](https://github.com/sqlsec/Snapdragon-Hackintosh/tree/c0d3d9870e02ab16f64d8cd9a497426002b2ec89/tools/stage1-kc/native-usb4)
* [Linux C 参考 qcom.c（固定提交）](https://github.com/valpackett/linux-qclaptops/blob/b97bcfe6f197f8b796f26c2c7fffd94893807fe0/drivers/thunderbolt/qcom.c)
* [Linux 官方 Hamoa/Purwa USB4 固件提交](https://kernel.googlesource.com/pub/scm/linux/kernel/git/firmware/linux-firmware.git/+/b8faa2ed07d5133a3e220bf9ca21caaae58e5723)

参考作者报告三端口 Router 冷启、CL0、XDomain 和 ThunderboltIP 已有进展；
PCIe/USB3/DP 隧道与并发测试仍不完整。不是独立复现。只阅读公开代码，
不复制 Apple 专有组件、Windows 固件或 macOS 驱动实现。

本机历史 baseline：Live Ubuntu 26.10 / 7.3.0-9-generic，
Thunderbolt devices 目录为空；启动硬盘盒在 lsusb -t 显示 UAS 10000M；
lspci 显示内置 PC411 SSD、WCN785x WiFi，没有证据表明外部 PCIe 隧道已建立。
这是用户截图，不代表整个系统所有 USB4 支持路径均已审计。

## 模块对照

| 参考文件 | Rust / Linux 工作 | 尚缺 |
|---|---|---|
| X1EUsb4Fw.h | firmware.rs 校验记录边界、空记录、重叠、数量上限，调用者给出可信 digest 和 SHA256 回调；C patch 先整体验证再写入 | 实际官方固件摘要及 kernel crypto 适配；C patch 不做摘要/重叠校验 |
| X1EUsb4Port.h / ConsumerHandoff | handoff.rs 单端口 ticket、USB/DP 独占确认、retire receipt、失败隔离 | Linux Type-C、xHCI/DRM 真实回执，序列化和事件代次接线 |
| X1EUsb4Regs.h / Retimer.h / Qmp.h | 仅作资源对照，以 Linux DTS、clock/reset、PHY、Type-C mux provider 为准 | 逐端口资源和 PS8830 拓扑的板级验证 |
| X1EUsb4RailArbiter.h | 保留共享供电的退役确认 | Linux regulator/PM 实际后端 |
| X1EUsb4R1Kernel.h | 仅研究控制器初始化、事件和环行为；不移植其直接 SMMU 配置 | DMA API、IOMMU、NHI ring、IRQ 和同步 |
| XDomain / Net | 之后用 Linux Thunderbolt 原生连接管理器对照 | XDomain 测试环境、授权和 DMA 隔离 |
| PCIe | 继续禁用 PCIE_QCOM_USB4 | 热插拔、授权、MSI、隔离及 NVMe I/O |

Windows 提取固件格式/摘要不能直接套到 linux-firmware 的 Hamoa 文件。
Rust 校验上限为 64 个记录，是保守实验策略而非 Qualcomm 协议规格。
Rust SHA256 测试使用回调替身验证错误传播，不是密码学算法测试。
PortGate 只允许 router0，未知板级身份、线缆、独立启动盘或 IOMMU 状态
一律拒绝；未连接 kernel_module.rs，不会实际拦截 C 驱动。
Router 使用连接代次识别休眠期间参数相同的新附件；调用者必须只提交
新事件（不能用重复轮询驱动），在真实后端复核当前连接。

## 验证

- cargo check --lib / cargo test --all-targets（x86-64 和 ARM64 CI）。
- scripts/check-kernel.sh：固定 Val 内核、应用两个 patch，编译 qcom.o、
  tunnel.o、QMP combo PHY、GCC 及 Yoga DTB。仅编译，不链接或启动。
- C reference 保持 PCIe RC 禁用，RFC 非 DMA 隧道拦截仍存在；默认禁止
  debugfs 写、DMA test、USB4 stream。RFC gate 不拦内部 DMA 或所有
  DMA 类型隧道，因此不能称为无 DMA 的内核。
- 真实电源、固件运行、CL0、端口拓扑、PCIe/NVMe 均未验证。
- 不提供可刷入或可启动的镜像。任何人后续测试需独立启动介质、可恢复
  环境、确认板级身份及 SMMU 配置；不要求项目所有者继续实机测试。

下一步：根据 pinned qcom.c 的资源获取/回滚顺序为 Rust 后端设计可编译
接口，并在目标内核的 rust-for-linux API 上编译验证；不能用纯 mock
通过来宣称硬件功能。
