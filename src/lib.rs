// SPDX-License-Identifier: GPL-2.0-only
//! Experimental offline Rust policies inspired by `birkskyum/yoga-slim7x-usb4` (`experiments/el1-pci0` +
//! `experiments/omarchy1` patches 0001–0015) targeting Linux 7.x with the latest
//! Qualcomm USB4 (QMP USB43DP PHY + GCC GDSC + Glymur/X1) patches.

#![cfg_attr(not(test), no_std)]

pub mod error;
pub mod gdsc;
pub mod firmware;
pub mod kernel_abi;
pub mod handoff;
pub mod router;
pub mod hal;
pub mod host;
pub mod imsi;
pub mod imsi_policy;
pub mod pci0_mem;
pub mod pcie;

// Legacy kernel_module.rs is intentionally excluded.
// Kbuild uses kernel/qcom_rust.rs with the real C reference driver.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::error::{Error, Result};
    use crate::gdsc::{
        check_gdsc_power_on, gdsc_power_off_with_selector_move, CFG_GDSCR_PWR_UP_COMPLETE_BIT,
        GCC_USB4_0_CFG_GDSCR, GCC_USB4_0_GDSCR, GDSCR_PWR_ON_BIT,
    };
    use crate::hal::{
        BridgeWindow, CmOps, DomainRetireReceipt, DwcMsiOps, HostStopReceipt, IrqDescriptor,
        IrqOps, Mmio, PhyClkMuxOps, PmRuntimeOps, QmpPhyMode, QmpUsb4PhyOps, ResetOps,
        ResourceType, TunnelStopReceipt, TypecOrientation, GIC_SPI_HWIRQ_OFFSET,
        IRQ_TYPE_LEVEL_HIGH,
    };
    use crate::host::{
        parse_batch_command, BatchTarget, HostParams, X1HostSession, X1PortState,
        X1_NEGOTIATION_ATTEMPTS, X1_ROUTER_RESETS_MASK,
    };
    use crate::imsi::{
        ImsiAdmission, ImsiReceiver, MSI_REG_CTRL_BLOCK_SIZE, PCIE_MSI_ADDR_HI, PCIE_MSI_ADDR_LO,
        PCIE_MSI_INTR0_ENABLE, PCIE_MSI_INTR0_MASK, PCIE_MSI_INTR0_STATUS, X1_CFG0_BASE,
        X1_CFG0_SIZE, X1_DBI_BASE, X1_DBI_SIZE, X1_MSI_BANKS, X1_MSI_BANK_SPIS, X1_PARF_BASE,
        X1_PARF_SIZE, X1_ROOT_VENDOR_DEVICE,
    };
    use crate::imsi_policy::{
        apply_global_policy, check_target_policy, ImsiPolicyState, PolicyAdmission,
        GLOBAL_GIC_SPI, PARF_BASE, PARF_INT_ALL_MASK, PARF_INT_ALL_STATUS, PARF_LINK_UP_BIT,
        PARF_MSI_BANKS_MASK, PARF_SIZE,
    };
    use crate::pci0_mem::{prepare_outbound_mem, MemState, OB1_ENABLE_BIT, OB1_REGION_CTRL2};
    use crate::pcie::{
        apply_root_port_fixup, RootPortInfo, PCI_CLASS_BRIDGE_PCI_NORMAL, PCI_CLASS_UNASSIGNED_FF,
        PCI_DEVICE_ID_QCOM_X1_PCI0_ROOT, PCI_VENDOR_ID_QCOM,
    };

    // -------------------------------------------------------------------------
    // Deterministic Hardware Mocks
    // -------------------------------------------------------------------------

    #[derive(Default)]
    struct MockMmio {
        regs: BTreeMap<u32, u32>,
        fail_write_offset: Option<u32>,
        corrupt_readback_offset: Option<u32>,
    }

    impl Mmio for MockMmio {
        fn read32(&self, offset: u32) -> Result<u32> {
            Ok(*self.regs.get(&offset).unwrap_or(&0))
        }
        fn write32(&mut self, offset: u32, value: u32) -> Result<()> {
            if self.fail_write_offset == Some(offset) {
                return Err(Error::Eio);
            }
            if self.corrupt_readback_offset == Some(offset) {
                self.regs.insert(offset, value ^ 1);
            } else {
                self.regs.insert(offset, value);
            }
            Ok(())
        }
    }

    #[derive(Default)]
    struct MockIrqs {
        descs: BTreeMap<i32, IrqDescriptor>,
        disabled_calls: Vec<i32>,
    }

    impl MockIrqs {
        fn with_yoga_defaults() -> Self {
            let mut m = Self::default();
            for (i, &spi) in X1_MSI_BANK_SPIS.iter().enumerate() {
                let irq = 100 + i as i32;
                m.descs.insert(
                    irq,
                    IrqDescriptor {
                        irq,
                        hwirq: spi + GIC_SPI_HWIRQ_OFFSET,
                        trigger_type: IRQ_TYPE_LEVEL_HIGH,
                        disabled: true,
                        has_action: false,
                        handler_data_tag: 0,
                        intc_matches: true,
                    },
                );
            }
            m.descs.insert(
                200,
                IrqDescriptor {
                    irq: 200,
                    hwirq: GLOBAL_GIC_SPI + GIC_SPI_HWIRQ_OFFSET,
                    trigger_type: IRQ_TYPE_LEVEL_HIGH,
                    disabled: true,
                    has_action: false,
                    handler_data_tag: 0,
                    intc_matches: true,
                },
            );
            m
        }

        fn attach_all_parents(&mut self, tag: usize) {
            for irq in 100..108 {
                self.descs.get_mut(&irq).unwrap().handler_data_tag = tag;
            }
        }
    }

    impl IrqOps for MockIrqs {
        fn describe(&self, irq: i32) -> Option<IrqDescriptor> {
            self.descs.get(&irq).copied()
        }
        fn disable_irq(&mut self, irq: i32) {
            self.disabled_calls.push(irq);
            if let Some(d) = self.descs.get_mut(&irq) {
                d.disabled = true;
            }
        }
        fn detach_chained_handler(&mut self, irq: i32) {
            if let Some(d) = self.descs.get_mut(&irq) {
                d.handler_data_tag = 0;
            }
        }
    }

    struct MockDwc {
        next_group: usize,
        release_count: usize,
        target_dma: u64,
        in_use_empty: bool,
        freed_domains: Vec<usize>,
    }

    impl Default for MockDwc {
        fn default() -> Self {
            Self {
                next_group: 1,
                release_count: 1,
                target_dma: 0x0000_0000_9000_0000,
                in_use_empty: true,
                freed_domains: Vec::new(),
            }
        }
    }

    impl DwcMsiOps for MockDwc {
        fn devres_open_group(&mut self) -> Result<usize> {
            let g = self.next_group;
            self.next_group += 1;
            Ok(g)
        }
        fn devres_close_group(&mut self, _group: usize) {}
        fn devres_release_group(&mut self, _group: usize) -> Result<usize> {
            Ok(self.release_count)
        }
        fn dw_msi_host_init(&mut self, _cfg0: u64, _vecs: u32) -> Result<(usize, u64, [i32; 8])> {
            Ok((0xDEAD_BEEF, self.target_dma, [100, 101, 102, 103, 104, 105, 106, 107]))
        }
        fn dw_msi_init(&mut self, dbi: &mut dyn Mmio, target: u64) -> Result<()> {
            dbi.write32(PCIE_MSI_ADDR_LO, target as u32)?;
            dbi.write32(PCIE_MSI_ADDR_HI, (target >> 32) as u32)?;
            for i in 0..X1_MSI_BANKS {
                let off = (i as u32) * MSI_REG_CTRL_BLOCK_SIZE;
                dbi.write32(PCIE_MSI_INTR0_MASK + off, u32::MAX)?;
                dbi.write32(PCIE_MSI_INTR0_ENABLE + off, u32::MAX)?;
                dbi.write32(PCIE_MSI_INTR0_STATUS + off, 0)?;
            }
            Ok(())
        }
        fn dw_msi_free(&mut self, domain_tag: usize) {
            self.freed_domains.push(domain_tag);
        }
        fn msi_irq_in_use_empty(&self) -> bool {
            self.in_use_empty
        }
    }

    #[derive(Default)]
    struct MockResets {
        router_mask: u32,
        tunnel_bcr_asserted: bool,
        log: Vec<&'static str>,
    }

    impl ResetOps for MockResets {
        fn read_router_reset_state(&self) -> Result<u32> {
            Ok(self.router_mask)
        }
        fn assert_router_resets(&mut self) -> Result<u32> {
            self.router_mask = X1_ROUTER_RESETS_MASK;
            self.log.push("assert_router_resets");
            Ok(11)
        }
        fn deassert_router_resets(&mut self) -> Result<u32> {
            self.router_mask = 0;
            self.log.push("deassert_router_resets");
            Ok(11)
        }
        fn assert_tunnel_bcr(&mut self) -> Result<()> {
            self.tunnel_bcr_asserted = true;
            self.log.push("assert_tunnel_bcr");
            Ok(())
        }
        fn deassert_tunnel_bcr(&mut self) -> Result<()> {
            self.tunnel_bcr_asserted = false;
            self.log.push("deassert_tunnel_bcr");
            Ok(())
        }
    }

    #[derive(Default)]
    struct MockQmpPhy {
        mode: Option<QmpPhyMode>,
        initialized: bool,
        powered: bool,
        log: Vec<&'static str>,
    }

    impl QmpUsb4PhyOps for MockQmpPhy {
        fn set_mode(&mut self, mode: QmpPhyMode) -> Result<()> {
            self.mode = Some(mode);
            self.log.push("set_mode");
            Ok(())
        }
        fn init(&mut self) -> Result<()> {
            self.initialized = true;
            self.log.push("init");
            Ok(())
        }
        fn power_on(&mut self) -> Result<()> {
            self.powered = true;
            self.log.push("power_on");
            Ok(())
        }
        fn power_off(&mut self) -> Result<()> {
            self.powered = false;
            self.log.push("power_off");
            Ok(())
        }
        fn exit(&mut self) -> Result<()> {
            self.initialized = false;
            self.log.push("exit");
            Ok(())
        }
    }

    struct MockPhyMux {
        enabled: [bool; 4],
        prepared: [bool; 4],
    }

    impl PhyClkMuxOps for MockPhyMux {
        fn is_enabled(&self, index: usize) -> bool {
            self.enabled[index]
        }
        fn is_prepared(&self, index: usize) -> bool {
            self.prepared[index]
        }
        fn set_zero_source(&mut self, index: usize, zero: bool) {
            self.enabled[index] = zero;
        }
    }

    #[derive(Default)]
    struct MockPm {
        refcount: i32,
        defer_next_put: bool,
    }

    impl PmRuntimeOps for MockPm {
        fn is_active(&self) -> bool {
            self.refcount > 0
        }
        fn get_noresume(&mut self) {
            self.refcount += 1;
        }
        fn resume_and_get(&mut self) -> Result<()> {
            self.refcount += 1;
            Ok(())
        }
        fn put_sync(&mut self) -> Result<()> {
            self.refcount -= 1;
            if self.defer_next_put {
                self.defer_next_put = false;
                return Err(Error::Ebusy);
            }
            Ok(())
        }
    }

    struct MockCm {
        pending: u32,
        idle: bool,
        now: u64,
        held_uid: Option<u64>,
    }

    impl Default for MockCm {
        fn default() -> Self {
            Self {
                pending: 0,
                idle: true,
                now: 0,
                held_uid: None,
            }
        }
    }

    impl CmOps for MockCm {
        fn events_pending(&self) -> u32 {
            self.pending
        }
        fn hold_pcie_tunnel(&mut self, router_uid: u64) -> Result<()> {
            self.held_uid = Some(router_uid);
            Ok(())
        }
        fn ctl_is_idle(&self) -> bool {
            self.idle
        }
        fn freeze_idle_cm(&mut self) -> Result<()> {
            Ok(())
        }
        fn stop_tunnel_hw(&mut self) -> Result<TunnelStopReceipt> {
            Ok(TunnelStopReceipt {
                finished: true,
                error: None,
                adapters: 2,
                hops: 4,
            })
        }
        fn stop_tunnel_pulled_sw(&mut self) -> Result<TunnelStopReceipt> {
            Ok(TunnelStopReceipt {
                finished: true,
                error: None,
                adapters: 0,
                hops: 0,
            })
        }
        fn stop_nhi_host(&mut self) -> Result<HostStopReceipt> {
            Ok(HostStopReceipt {
                attempted: true,
                finished: true,
                error: None,
                ctl_closed: true,
                irq_disabled: true,
                callbacks_drained: true,
                rings_disabled: 2,
                rx_options: 0,
                tx_options: 0,
            })
        }
        fn retire_domain(&mut self, _idle: bool) -> Result<DomainRetireReceipt> {
            Ok(DomainRetireReceipt {
                attempted: true,
                cm_finished: true,
                control_finished: true,
                domain_unpublished: true,
                domain_unregistered: true,
                domain_retired: true,
                qnhi_released: true,
                qnhi_irq_requested: false,
                qnhi_accept_rearm: false,
                qnhi_going_away: true,
                error: None,
            })
        }
        fn sleep_ms(&mut self, ms: u32) -> Result<()> {
            self.now += ms as u64;
            if self.pending > 0 {
                self.pending -= 1;
            }
            Ok(())
        }
        fn now_ms(&self) -> u64 {
            self.now
        }
    }

    fn default_imsi_admission() -> ImsiAdmission {
        ImsiAdmission {
            machine_is_yoga_slim7x: true,
            host_node_matches: true,
            owner_node_matches: true,
            smmu_reserved_v3: true,
            pci_msi_enabled: true,
            has_forbidden_dt_props: false,
            drivers_suppress_bind: true,
            bridge_parent_matches: true,
            bridge_bus_unpublished: true,
            bridge_has_msi_domain: false,
            root_range: (X1_DBI_BASE, X1_DBI_SIZE),
            config_range: (X1_CFG0_BASE, X1_CFG0_SIZE),
            parf_range: (X1_PARF_BASE, X1_PARF_SIZE),
            parent_irqs: [100, 101, 102, 103, 104, 105, 106, 107],
            global_irq: 200,
        }
    }

    fn powered_gcc() -> MockMmio {
        let mut gcc = MockMmio::default();
        gcc.regs.insert(GCC_USB4_0_GDSCR, GDSCR_PWR_ON_BIT);
        gcc.regs.insert(GCC_USB4_0_CFG_GDSCR, CFG_GDSCR_PWR_UP_COMPLETE_BIT);
        gcc
    }

    /// Sets up an active, connected Gen-1 Omarchy session with prepared iMSI-RX and published NVMe.
    fn setup_connected_session(
        port: &mut X1PortState,
        dbi: &mut MockMmio,
        irqs: &mut MockIrqs,
        dwc: &mut MockDwc,
        resets: &mut MockResets,
        pm: &mut MockPm,
        phy: &mut MockQmpPhy,
        cm: &mut MockCm,
    ) -> X1HostSession {
        let gcc = powered_gcc();
        let mut host = X1HostSession::new(HostParams::default(), 1);
        host.activate(port, &gcc, resets, pm, phy, |_| Ok(())).unwrap();

        dbi.regs.insert(0, X1_ROOT_VENDOR_DEVICE);
        host.pcie
            .receiver
            .prepare(&default_imsi_admission(), dbi, irqs, dwc, || Ok(()), || Ok(()), |_| Ok(()), |_| Ok(()))
            .unwrap();
        irqs.attach_all_parents(0xCAFE);
        host.pcie.context_active = true;
        host.pcie.state.prepared = true;
        host.pcie.state.host_published = true;
        host.pcie.state.nvme_bound = true;
        host.pcie.receiver.bridge_bus_published = true;
        host.pcie.receiver.bridge_registered = true;
        host.drain_cm_and_hold(cm, 0x1122_3344).unwrap();
        host
    }

    // -------------------------------------------------------------------------
    // Unit & Failure-Injection Test Suite (12 Tests)
    // -------------------------------------------------------------------------

    #[test]
    fn test_01_pci0_outbound_mem_prepare_and_oneshot() {
        let mut mmio = MockMmio::default();
        let mut state = MemState::default();
        prepare_outbound_mem(&mut mmio, &mut state, || Ok(()), |_| Ok(())).unwrap();
        assert!(state.complete);
        assert!(state.enable_issued);
        assert_eq!(state.writes, 8);
        assert_eq!(mmio.read32(OB1_REGION_CTRL2).unwrap(), OB1_ENABLE_BIT);
        assert_eq!(
            prepare_outbound_mem(&mut mmio, &mut state, || Ok(()), |_| Ok(())),
            Err(Error::Ealready)
        );
    }

    #[test]
    fn test_02_imsi_policy_global_and_target_window_exclusion() {
        let adm = PolicyAdmission {
            machine_is_yoga_slim7x: true,
            host_node_matches: true,
            owner_node_matches: true,
            bridge_parent_matches: true,
            bridge_bus_unpublished: true,
            drivers_suppress_bind: true,
            parf_start: PARF_BASE,
            parf_size: PARF_SIZE,
            pdev_pm_active: true,
            owner_pm_active: true,
            expected_global_irq: 200,
        };
        let mut parf = MockMmio::default();
        parf.regs.insert(PARF_INT_ALL_STATUS, PARF_LINK_UP_BIT);
        parf.regs.insert(PARF_INT_ALL_MASK, PARF_LINK_UP_BIT);

        let irqs = MockIrqs::with_yoga_defaults();
        let mut st = ImsiPolicyState::default();
        apply_global_policy(&mut st, &adm, &mut parf, &irqs, 200, || Ok(())).unwrap();
        assert!(st.global_ready);
        assert_eq!(st.mask_after, PARF_LINK_UP_BIT | PARF_MSI_BANKS_MASK);

        let windows = [BridgeWindow {
            kind: ResourceType::Mem,
            start: 0x4000_0000,
            end: 0x4fff_ffff,
            offset: 0,
        }];
        let mut st_bad = ImsiPolicyState::default();
        assert_eq!(
            check_target_policy(&mut st_bad, &adm, &windows, 0x4000_1000, || Ok(())),
            Err(Error::Erange)
        );

        check_target_policy(&mut st, &adm, &windows, 0x9000_0000, || Ok(())).unwrap();
        assert!(st.target_ready);
    }

    #[test]
    fn test_03_imsi_zero_devres_release_rejected_as_enoent() {
        let mut dbi = MockMmio::default();
        dbi.regs.insert(0, X1_ROOT_VENDOR_DEVICE);
        let mut irqs = MockIrqs::with_yoga_defaults();
        let mut dwc = MockDwc::default();
        dwc.release_count = 0; // Simulate zero non-group resources released.
        let mut rx = ImsiReceiver::default();

        rx.prepare(&default_imsi_admission(), &mut dbi, &irqs, &mut dwc, || Ok(()), || Ok(()), |_| Ok(()), |_| Ok(()))
            .unwrap();
        irqs.attach_all_parents(0xCAFE);
        rx.stop_retained(&mut dbi, &mut irqs, &dwc, 0xCAFE).unwrap();

        assert_eq!(rx.release_stopped(&irqs, &mut dwc, || Ok(())), Err(Error::Enoent));
        assert!(!rx.receipt.released);
        assert_eq!(rx.receipt.release_error, Some(Error::Enoent));
    }

    #[test]
    fn test_04_imsi_stop_bank_readback_failure_still_detaches_all_parents() {
        let mut dbi = MockMmio::default();
        dbi.regs.insert(0, X1_ROOT_VENDOR_DEVICE);
        let mut irqs = MockIrqs::with_yoga_defaults();
        let mut dwc = MockDwc::default();
        let mut rx = ImsiReceiver::default();

        rx.prepare(&default_imsi_admission(), &mut dbi, &irqs, &mut dwc, || Ok(()), || Ok(()), |_| Ok(()), |_| Ok(()))
            .unwrap();
        irqs.attach_all_parents(0xCAFE);

        // Inject readback corruption on bank 3's ENABLE register.
        dbi.corrupt_readback_offset = Some(PCIE_MSI_INTR0_ENABLE + 3 * MSI_REG_CTRL_BLOCK_SIZE);
        assert_eq!(rx.stop_retained(&mut dbi, &mut irqs, &dwc, 0xCAFE), Err(Error::Eio));
        assert!(!rx.receipt.stop.finished);
        assert_eq!(rx.receipt.stop.banks_disabled, 3);
        // Critical safety invariant: ALL 8 parent chained handlers must still be detached.
        assert_eq!(rx.receipt.stop.parents_detached, 8);
        assert_eq!(irqs.disabled_calls.len(), 8);
    }

    #[test]
    fn test_05_gdsc_power_on_and_phy_selector_move_rollback() {
        let mut gcc = MockMmio::default();
        assert_eq!(check_gdsc_power_on(&gcc), Err(Error::Enodev));
        gcc.regs.insert(GCC_USB4_0_GDSCR, GDSCR_PWR_ON_BIT);
        gcc.regs.insert(GCC_USB4_0_CFG_GDSCR, CFG_GDSCR_PWR_UP_COMPLETE_BIT);
        check_gdsc_power_on(&gcc).unwrap();

        let mut mux_busy = MockPhyMux {
            enabled: [false, true, true, false],
            prepared: [true, false, false, false],
        };
        assert_eq!(
            gdsc_power_off_with_selector_move(&mut mux_busy, || Ok(())),
            Err(Error::Ebusy)
        );

        let mut mux = MockPhyMux {
            enabled: [false, true, true, false],
            prepared: [false; 4],
        };
        assert_eq!(
            gdsc_power_off_with_selector_move(&mut mux, || Err(Error::Ebusy)),
            Err(Error::Ebusy)
        );
        assert!(!mux.enabled[0]);

        gdsc_power_off_with_selector_move(&mut mux, || Ok(())).unwrap();
        assert!(mux.enabled[0]);
    }

    #[test]
    fn test_06_root_port_fixup() {
        let mut rp = RootPortInfo {
            machine_is_yoga_slim7x: true,
            is_root_bus: true,
            domain_nr: 0,
            bus_nr: 0,
            devfn: 0,
            vendor: PCI_VENDOR_ID_QCOM,
            device: PCI_DEVICE_ID_QCOM_X1_PCI0_ROOT,
            is_bridge_hdr: true,
            multifunction: false,
            is_pcie_root_port: true,
            host_node_matches: true,
            class: PCI_CLASS_UNASSIGNED_FF,
            no_msi: false,
        };
        assert!(apply_root_port_fixup(&mut rp));
        assert_eq!(rp.class, PCI_CLASS_BRIDGE_PCI_NORMAL);
        assert!(rp.no_msi);
    }

    #[test]
    fn test_07_patch_0001_rearm_and_patch_0002_parse() {
        assert_eq!(
            parse_batch_command(b"inventory any\n", true).unwrap(),
            BatchTarget { uid: 0, vendor: 0, device: 0 }
        );
        assert_eq!(
            parse_batch_command(b"inventory 0123456789abcdef 144d:a80a\n", false).unwrap(),
            BatchTarget { uid: 0x0123456789abcdef, vendor: 0x144d, device: 0xa80a }
        );

        let mut port = X1PortState::default();
        let mut host = X1HostSession::new(HostParams::default(), 1);
        host.batch_attempted = true;
        host.batch_waiting = true;
        for i in 0..X1_NEGOTIATION_ATTEMPTS {
            host.on_typec_orientation(&mut port, TypecOrientation::None, i as u64 * 100)
                .unwrap();
            assert!(host.negotiation_rearm);
        }
        assert_eq!(
            host.on_typec_orientation(&mut port, TypecOrientation::None, 2000),
            Err(Error::Etimedout)
        );
    }

    #[test]
    fn test_08_idle_retire_once_strict_predicates_and_gen2_reactivation() {
        let mut port = X1PortState::default();
        let gcc = powered_gcc();
        let mut resets = MockResets::default();
        let mut pm = MockPm { refcount: 0, defer_next_put: true };
        let mut phy = MockQmpPhy::default();
        let mut cm = MockCm::default();

        let mut host = X1HostSession::new(HostParams::default(), 1);
        host.activate(&mut port, &gcc, &mut resets, &mut pm, &mut phy, |_| Ok(())).unwrap();
        host.batch_attempted = true;
        host.batch_waiting = true;
        host.pcie.state.prepared = true;

        host.idle_retire_once(b"retire-idle-v1\n", &mut port, &mut resets, &mut pm, &mut phy, &mut cm)
            .unwrap();
        assert!(host.idle_retired);
        assert!(host.fully_retired);
        assert!(port.baseline_released);
        assert!(!resets.tunnel_bcr_asserted);
        assert_eq!(resets.router_mask, 0);
        assert_eq!(pm.refcount, 0);
        assert!(!phy.powered && !phy.initialized);

        // Gen 2 activation cleanly consumes baseline_released.
        let mut host2 = X1HostSession::new(HostParams::default(), 2);
        host2.activate(&mut port, &gcc, &mut resets, &mut pm, &mut phy, |_| Ok(())).unwrap();
        assert!(host2.activated);
        assert!(!port.baseline_released);
        assert_eq!(phy.mode, Some(QmpPhyMode::Usb4));
    }

    #[test]
    fn test_09_eject_retire_once_full_pipeline_and_reset_order() {
        let mut port = X1PortState::default();
        let mut dbi = MockMmio::default();
        let mut irqs = MockIrqs::with_yoga_defaults();
        let mut dwc = MockDwc::default();
        let mut resets = MockResets::default();
        let mut pm = MockPm::default();
        let mut phy = MockQmpPhy::default();
        let mut cm = MockCm::default();

        let mut host = setup_connected_session(
            &mut port, &mut dbi, &mut irqs, &mut dwc, &mut resets, &mut pm, &mut phy, &mut cm,
        );

        host.eject_retire_once(
            b"retire-eject-v1\n",
            &mut port,
            &mut dbi,
            &mut irqs,
            &mut dwc,
            &mut resets,
            &mut pm,
            &mut phy,
            &mut cm,
            0xCAFE,
            || Ok(()),
            || Ok(()),
        )
        .unwrap();

        assert!(host.eject_retired);
        assert!(host.fully_retired);
        assert_eq!(host.tunnel_stop.adapters, 2);
        assert_eq!(host.tunnel_stop.hops, 4);
        assert!(port.baseline_released);
        assert_eq!(resets.router_mask, 0);
        assert!(!resets.tunnel_bcr_asserted);
        assert_eq!(pm.refcount, 0);
        // Patch 0015 invariant: router resets released BEFORE tunnel BCR.
        let n = resets.log.len();
        assert_eq!(resets.log[n - 2], "deassert_router_resets");
        assert_eq!(resets.log[n - 1], "deassert_tunnel_bcr");
    }

    #[test]
    fn test_10_pulled_retire_once_blocks_config_access_and_releases_resets() {
        let mut port = X1PortState::default();
        let mut dbi = MockMmio::default();
        let mut irqs = MockIrqs::with_yoga_defaults();
        let mut dwc = MockDwc::default();
        let mut resets = MockResets::default();
        let mut pm = MockPm::default();
        let mut phy = MockQmpPhy::default();
        let mut cm = MockCm::default();

        let mut host = setup_connected_session(
            &mut port, &mut dbi, &mut irqs, &mut dwc, &mut resets, &mut pm, &mut phy, &mut cm,
        );

        // Cable physically pulled without Eject.
        host.on_typec_orientation(&mut port, TypecOrientation::None, 5000).unwrap();
        assert!(host.pulled);
        assert_eq!(host.pcie.check_config_access(), Err(Error::Enodev));

        host.pulled_retire_once(
            b"retire-pulled-v1",
            &mut port,
            &mut dbi,
            &mut irqs,
            &mut dwc,
            &mut resets,
            &mut pm,
            &mut phy,
            &mut cm,
            0xCAFE,
            || Ok(()),
            || Ok(()),
        )
        .unwrap();

        assert!(host.pulled_retired);
        assert!(host.fully_retired);
        assert_eq!(host.tunnel_stop.adapters, 0);
        assert_eq!(host.tunnel_stop.hops, 0);
        assert!(port.baseline_released);
        assert_eq!(resets.router_mask, 0);
        assert!(!resets.tunnel_bcr_asserted);
        assert_eq!(pm.refcount, 0);
    }

    #[test]
    fn test_11_fail_closed_platform_owner_stopped_rejects_incomplete_receipt() {
        let host = X1HostSession::new(HostParams::default(), 1);
        assert_eq!(host.platform_owner_stopped(), Err(Error::Eperm));
        assert_eq!(host.idle_platform_owner_stopped(), Err(Error::Eperm));
    }

    #[test]
    fn test_12_general_state_sysfs_formatting() {
        let host = X1HostSession::new(HostParams::default(), 1);
        let mut out = String::new();
        host.format_general_state(&mut out).unwrap();
        assert!(out.contains("busy=0 enabled=1 admitted=1"));
        assert!(out.contains("idle_retire_stage=none"));
        assert!(out.contains("pulled_retire_stage=none"));
        assert!(out.ends_with("cached=1\n"));
    }
}
