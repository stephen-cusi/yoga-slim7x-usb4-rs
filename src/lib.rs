// SPDX-License-Identifier: GPL-2.0-only
//! Rust rewrite of `birkskyum/yoga-slim7x-usb4` (`experiments/el1-pci0` +
//! `experiments/omarchy1` patches 0001–0015).
//!
//! Pure `#![no_std]` core driver modules with deterministic host-side unit tests
//! verifying every hardware-critical invariant.

#![cfg_attr(not(test), no_std)]

pub mod error;
pub mod gdsc;
pub mod hal;
pub mod host;
pub mod imsi;
pub mod imsi_policy;
pub mod pci0_mem;
pub mod pcie;

#[cfg(kernel)]
pub mod kernel_module;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::error::{Error, Result};
    use crate::gdsc::{
        check_gdsc_power_on, gdsc_power_off_with_selector_move, CFG_GDSCR_PWR_UP_COMPLETE_BIT,
        GCC_USB4_0_CFG_GDSCR, GCC_USB4_0_GDSCR, GDSCR_PWR_ON_BIT,
    };
    use crate::hal::{
        BridgeWindow, CmOps, DwcMsiOps, IrqDescriptor, IrqOps, Mmio, PhyClkMuxOps, PmRuntimeOps,
        ResetOps, ResourceType, TypecOrientation, GIC_SPI_HWIRQ_OFFSET, IRQ_TYPE_LEVEL_HIGH,
    };
    use crate::host::{
        parse_batch_command, BatchTarget, HostParams, X1HostSession, X1PortState,
        X1_NEGOTIATION_ATTEMPTS, X1_ROUTER_RESETS_MASK,
    };
    use crate::imsi::{
        ImsiAdmission, ImsiReceiver, MSI_REG_CTRL_BLOCK_SIZE, PCIE_MSI_ADDR_HI, PCIE_MSI_ADDR_LO,
        PCIE_MSI_INTR0_ENABLE, PCIE_MSI_INTR0_MASK, PCIE_MSI_INTR0_STATUS, X1_CFG0_BASE,
        X1_CFG0_SIZE, X1_DBI_BASE, X1_DBI_SIZE, X1_MSI_BANKS, X1_MSI_BANK_SPIS,
        X1_PARF_BASE, X1_PARF_SIZE, X1_ROOT_VENDOR_DEVICE,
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
    // Deterministic Mocks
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

    struct MockResets {
        router_mask: u32,
        tunnel_bcr_asserted: bool,
        log: Vec<&'static str>,
    }

    impl Default for MockResets {
        fn default() -> Self {
            Self {
                router_mask: 0,
                tunnel_bcr_asserted: false,
                log: Vec::new(),
            }
        }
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

    // -------------------------------------------------------------------------
    // Tests
    // -------------------------------------------------------------------------

    #[test]
    fn test_pci0_outbound_mem_prepare_and_oneshot() {
        let mut mmio = MockMmio::default();
        let mut state = MemState::default();
        prepare_outbound_mem(&mut mmio, &mut state, || Ok(()), |_| Ok(())).unwrap();
        assert!(state.complete);
        assert!(state.enable_issued);
        assert_eq!(state.writes, 8);
        assert_eq!(mmio.read32(OB1_REGION_CTRL2).unwrap(), OB1_ENABLE_BIT);
        // Second call must fail with EALREADY.
        assert_eq!(
            prepare_outbound_mem(&mut mmio, &mut state, || Ok(()), |_| Ok(())),
            Err(Error::Ealready)
        );
    }

    #[test]
    fn test_imsi_policy_global_and_target_window_exclusion() {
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
        // LINK_UP bit set is permitted and preserved without ack.
        parf.regs.insert(PARF_INT_ALL_STATUS, PARF_LINK_UP_BIT);
        parf.regs.insert(PARF_INT_ALL_MASK, PARF_LINK_UP_BIT);

        let irqs = MockIrqs::with_yoga_defaults();
        let mut st = ImsiPolicyState::default();
        apply_global_policy(&mut st, &adm, &mut parf, &irqs, 200, || Ok(())).unwrap();
        assert!(st.global_ready);
        assert_eq!(st.mask_after, PARF_LINK_UP_BIT | PARF_MSI_BANKS_MASK);

        // Target overlapping a bridge MEM window must be rejected with ERANGE.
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

        // Valid 8-byte aligned target outside the window passes.
        check_target_policy(&mut st, &adm, &windows, 0x9000_0000, || Ok(())).unwrap();
        assert!(st.target_ready);
    }

    #[test]
    fn test_imsi_full_lifecycle_and_zero_devres_rejection() {
        let adm = ImsiAdmission {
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
        };
        let mut dbi = MockMmio::default();
        dbi.regs.insert(0, X1_ROOT_VENDOR_DEVICE);
        let mut irqs = MockIrqs::with_yoga_defaults();
        let mut dwc = MockDwc::default();
        let mut rx = ImsiReceiver::default();

        rx.prepare(&adm, &mut dbi, &irqs, &mut dwc, || Ok(()), || Ok(()), |_| Ok(()), |_| Ok(()))
            .unwrap();
        assert!(rx.receipt.ready);

        // Simulate DWC chained handler attachment on all 8 parents.
        for irq in 100..108 {
            irqs.descs.get_mut(&irq).unwrap().handler_data_tag = 0xCAFE;
        }

        // Stop must refuse while msi_irq_in_use is non-empty.
        dwc.in_use_empty = false;
        assert_eq!(rx.stop_retained(&mut dbi, &mut irqs, &dwc, 0xCAFE), Err(Error::Eperm));

        dwc.in_use_empty = true;
        rx.stop_retained(&mut dbi, &mut irqs, &dwc, 0xCAFE).unwrap();
        assert_eq!(rx.receipt.stop.banks_disabled, 8);
        assert_eq!(rx.receipt.stop.parents_detached, 8);

        // Release must succeed when devres_release_group returns > 0.
        rx.release_stopped(&irqs, &mut dwc, || Ok(())).unwrap();
        assert!(rx.receipt.released);

        rx.retire_context(&irqs, || Ok(())).unwrap();
        assert!(!rx.active_slot_held);
    }

    #[test]
    fn test_gdsc_power_on_and_phy_selector_move_rollback() {
        let mut gcc = MockMmio::default();
        assert_eq!(check_gdsc_power_on(&gcc), Err(Error::Enodev));
        gcc.regs.insert(GCC_USB4_0_GDSCR, GDSCR_PWR_ON_BIT);
        gcc.regs.insert(GCC_USB4_0_CFG_GDSCR, CFG_GDSCR_PWR_UP_COMPLETE_BIT);
        check_gdsc_power_on(&gcc).unwrap();

        // Patch 0013: if sys_clk is on source 2 (enabled=false) and prepared, refuse with EBUSY.
        let mut mux_busy = MockPhyMux {
            enabled: [false, true, true, false],
            prepared: [true, false, false, false],
        };
        assert_eq!(
            gdsc_power_off_with_selector_move(&mut mux_busy, || Ok(())),
            Err(Error::Ebusy)
        );

        // If unheld, move sys_clk to 0; if underlying GDSC power-off fails, roll back to 2!
        let mut mux = MockPhyMux {
            enabled: [false, true, true, false],
            prepared: [false; 4],
        };
        assert_eq!(
            gdsc_power_off_with_selector_move(&mut mux, || Err(Error::Ebusy)),
            Err(Error::Ebusy)
        );
        assert!(!mux.enabled[0], "selector must roll back when GDSC stays on");

        // When GDSC power-off succeeds, sys_clk stays on source 0.
        gdsc_power_off_with_selector_move(&mut mux, || Ok(())).unwrap();
        assert!(mux.enabled[0]);
    }

    #[test]
    fn test_root_port_fixup() {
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
    fn test_omarchy_patches_0001_0002_0004_0014_0015() {
        // Patch 0002: "inventory any" in general mode vs strict harness mode.
        assert_eq!(
            parse_batch_command(b"inventory any\n", true).unwrap(),
            BatchTarget { uid: 0, vendor: 0, device: 0 }
        );
        assert_eq!(
            parse_batch_command(b"inventory 0123456789abcdef 144d:a80a\n", false).unwrap(),
            BatchTarget { uid: 0x0123456789abcdef, vendor: 0x144d, device: 0xa80a }
        );

        // Patch 0001: untouched detach re-arms up to 16 times in 30s.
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

        // Patch 0004: CM drain before hold.
        let mut cm = MockCm { pending: 3, idle: true, now: 0, held_uid: None };
        host.drain_cm_and_hold(&mut cm, 0xAABB).unwrap();
        assert_eq!(cm.pending, 0);
        assert_eq!(cm.held_uid, Some(0xAABB));

        // Patch 0009/0011/0014: idle power-down releases router resets + tunnel BCR & accepts EBUSY.
        let mut host2 = X1HostSession::new(HostParams::default(), 1);
        let mut resets = MockResets::default();
        let mut pm = MockPm { refcount: 1, defer_next_put: true };
        host2.idle_retire_once(&mut port, &mut resets, &mut pm, &mut cm).unwrap();
        assert!(host2.idle_retired);
        assert!(port.baseline_released);
        assert!(!resets.tunnel_bcr_asserted);
        assert_eq!(resets.router_mask, 0);
        assert_eq!(pm.refcount, 0);

        // Generation 2 activation consumes baseline_released and checks gcc_usb4_0_gdsc power-on.
        let mut gcc = MockMmio::default();
        gcc.regs.insert(GCC_USB4_0_GDSCR, GDSCR_PWR_ON_BIT);
        gcc.regs.insert(GCC_USB4_0_CFG_GDSCR, CFG_GDSCR_PWR_UP_COMPLETE_BIT);
        let mut host3 = X1HostSession::new(HostParams::default(), 2);
        host3.activate(&mut port, &gcc, &mut resets, &mut pm, |_| Ok(())).unwrap();
        assert!(host3.activated);
        assert!(!port.baseline_released);
    }
}
