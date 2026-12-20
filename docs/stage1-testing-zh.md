# Yoga Slim 7x X1E80100 USB4 v0.2-alpha.1 第一阶段

**不是可用的 Rust 硬件驱动发布。** 这个版本将控制器链路测试与 Rust
核心逻辑测试分开。首先使用 Qualcomm C 参考实现验证 Router、固件、
Type-C、PHY 与时钟；PCIe RC 不启用，PCIe/USB3/DP 隧道不激活。
你的 NVMe 盒在这个阶段不会出现为 NVMe 块设备，这是预期结果。
下一阶段须实现 PCIe IOMMU/DMA 策略、IRQ 所有权与 Rust kernel bindings。

适用目标：Lenovo Yoga Slim 7x 14Q8X9 / 83ED **第一代 X Elite**。
不适用于同名 Glymur/X2 设备。Router0 对应 ss0 PHY，推测对应原实验
项目的左后端口；必须通过日志验证，勿假定其他端口可用。

## 1. Windows 11 ARM 双系统准备

建议 Ubuntu 26.04 LTS Desktop ARM64（不是 amd64、不是 Raspberry Pi）。
官方下载：https://download.cdimage.ubuntu.com/ubuntu/releases/26.04/release/
直接 ISO：https://download.cdimage.ubuntu.com/ubuntu/releases/26.04/release/ubuntu-26.04-desktop-arm64.iso

在 Windows 备份文件、BitLocker 恢复密钥，保留 Windows 及恢复/EFI 分区。
下载 ISO 并与同目录 SHA256SUMS 比较。使用可信镜像写盘工具写入单独的
U 盘。先使用 UEFI 一次性启动菜单选择 U 盘，试用系统，确认键盘、触控板、
Wi-Fi、显示和内部存储。若未识别 X1E80100 Yoga 设备树或无法启动，停止，
不要安装。必要时临时禁用 Secure Boot 前须保存 BitLocker 恢复密钥。
仅在有完整备份且确认设备正常后，Windows 磁盘管理压缩 NTFS 分区，
留出约 120 GB 未分配空间；使用安装器的 alongside / 手动未分配空间方案。
不要选择 erase disk。若安装器不支持安全双启动，不继续。
保留正常发行版内核作为回退。不要将实验 NVMe 硬盘盒用作系统盘。

Omarchy ARM nightly/edge 是历史参考环境，若其下载站无法访问，不必使用：
https://github.com/omacom/omarchy/discussions/10426

## 2. 正常系统内收集基线

    uname -a
    tr '\0' '\n' </proc/device-tree/compatible
    lsblk -o NAME,TYPE,TRAN,SIZE,RO,MOUNTPOINTS
    sudo dmesg | grep -Ei 'EL2|EL1|IOMMU|SMMU|USB4|Thunderbolt'
    ls /lib/firmware/qcom/x1e80100/usb4.bin*

必须确认 arm64、x1e80100 和 Yoga 对应设备树。若 USB4 固件缺失，从系统
linux-firmware 包更新，或从 linux-firmware 官方仓库取得对应的
qcom/x1e80100/usb4.bin；不要从不明第三方下载。记录摘要并保留旧文件。

## 3. 编译（不安装）

    sudo apt update
    sudo apt install git build-essential bc bison flex libssl-dev libelf-dev dwarves cpio rsync kmod zstd python3 libncurses-dev pciutils usbutils
    git clone -b usb4-v0.2-stage1 https://github.com/stephen-cusi/yoga-slim7x-usb4-rs.git
    cd yoga-slim7x-usb4-rs
    bash scripts/prepare-kernel.sh
    bash scripts/build-kernel.sh

使用当前系统的内核配置作为输入，或向 build 脚本提供第三个参数（配置路径）。
构建脚本默认 4 个并行任务，用 JOBS=8 可调整。源码固定到
valpackett/linux-qclaptops b97bcfe6f197f8b796f26c2c7fffd94893807fe0。
它会拒绝错误版本、未应用的补丁和 PCIe RC 已启用的配置。
输出 Build/DTB、modules 与 kernelrelease.txt 位于 build-router0。
首次构建需要足够磁盘空间。**不会自动覆盖 /boot 或安装模块。**

先发给维护者 build-router0/kernelrelease.txt、uname -a 以及
`findmnt /boot /boot/efi`（可分别运行）、`lsblk -f` 的结果。
在确定实际 bootloader、initramfs 和 DTB 加载方式之前，不运行 make install
或覆盖原 DTB。不得将 EL2 overlay 用于未确认处于 EL2 的设备。
确认后配置独立内核启动项和原系统回退项，安装匹配版本的模块、initramfs、
Image、DTB，再启动实验系统；不要升级/删除旧内核。

## 4. 第一阶段实机测试（先不接存储）

启动实验内核后，确认 uname 包含 -yoga-usb4-stage1，并确认正确 DTB。
关闭文件管理器自动挂载。先保持所有 USB4 外设拔出，保留电源。
若有 qcom 固件、时钟、SError、系统死锁错误，不再插设备。

    sudo modprobe thunderbolt_qcom
    sudo bash scripts/collect-logs.sh > stage1-empty.txt
    sudo dmesg -w

确认 Router 0 bound、固件加载和 Thunderbolt Domain 正常，再使用无重要数据的
USB4 NVMe 盒，先接左后端口，观察 USB4 Router/link 和 dmesg。
该阶段只有链接检测，不应枚举隧道 NVMe；不要执行 fio、dd、格式化、
写入/挂载、强制授权、SMMU bypass 或未知 USB4 设备测试。
正常拔出并观察日志，若失败立即停止。不要立即做连续压力或睡眠测试。

    sudo bash scripts/collect-logs.sh > stage1-attached.txt

记录接入前后及拔出后日志。日志可能包含硬件标识，分享前检查敏感信息。
若内核出现硬锁死，下一次从原正常内核启动并采集 `journalctl -k -b -1`、
如有 pstore 则保留日志。强制关机前尽可能确保内部磁盘没有写任务。

## 5. Rust 离线测试

    cargo check --lib
    cargo test

Rust router/firmware 是独立的可测试策略逻辑，未连接 C 参考驱动。
下一阶段需要完成 real kernel probe、NHI、IRQ、clock、PHY/PM 绑定和 Rust/C
交界验证，不能把当前阶段当成完整重写或真机测试成功。

## Sources

* Qualcomm Router RFC 13/15: https://lists.openwall.net/linux-kernel/2026/11/24/2952
* RFC 12/15 tunnel gate: https://lists.openwall.net/linux-kernel/2026/11/24/2949
* Val Hamoa router: https://github.com/valpackett/linux-qclaptops/commit/0525c59e495c9cf5e07cd2e32f68d7dff0c9906e
* Val board wiring pattern: https://github.com/valpackett/linux-qclaptops/commit/cf4c3faf087165dbfad5ef8e21596ff89813d80e
* Val PCIe RC: https://github.com/valpackett/linux-qclaptops/commit/d6498c06504d3f6b17876e13bdd98cb246072c79
* birkskyum prior Yoga experiments: https://github.com/birkskyum/yoga-slim7x-usb4
