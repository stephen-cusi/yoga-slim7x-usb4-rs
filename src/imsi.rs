// SPDX-License-Identifier: GPL-2.0-only
//! EL1 DesignWare PCI0 iMSI-RX receiver lifecycle (`x1-imsi.c` port).
//!
//! Covers:
//! - Hardware admission for `/soc@0/pcie-imsi@400000000` (`birk,yoga-x1-pci0-imsi-local`),
//!   exact 8 MSI bank SPIs `[655, 657, 664, 668, 348, 349, 351, 702]` + global SPI `167`,
//!   and SMMU `status = "reserved"`.
//! - Checked 8-bank DBI masking/enabling and isolated devres-group ownership of the
//!   DWC coherent MSI target.
//! - Ordered 3-phase retirement (`stop_retained` -> `release_stopped` -> `retire_context`):
//!   never detaches IRQs while holding the bank spinlock, detaches all 8 parent handlers
//!   even on a bank readback error, and requires `devres_release_group > 0`.

use crate::error::{Error, Result};
use crate::hal::{
    DwcMsiOps, IrqOps, Mmio, GIC_SPI_HWIRQ_OFFSET, IRQ_TYPE_LEVEL_HIGH,
};

pub const X1_DBI_BASE: u64 = 0x4_0000_0000;
pub const X1_DBI_SIZE: u64 = 0x2000;
pub const X1_CFG0_BASE: u64 = 0x4_0010_0000;
pub const X1_CFG0_SIZE: u64 = 0x1000;
pub const X1_PARF_BASE: u64 = 0x01c2_8000;
pub const X1_PARF_SIZE: u64 = 0x8000;

/// Expected QCOM PCI0 root-port vendor/device ID at DBI + 0x0.
pub const X1_ROOT_VENDOR_DEVICE: u32 = 0x0111_17cb;

/// Qualcomm-supplied GIC SPIs for the 8 DWC MSI banks and 1 global IRQ.
pub const X1_MSI_BANK_SPIS: [u32; 8] = [655, 657, 664, 668, 348, 349, 351, 702];
pub const X1_GLOBAL_SPI: u32 = 167;

/// DesignWare PCIe iMSI-RX DBI register offsets.
pub const PCIE_MSI_ADDR_LO: u32 = 0x820;
pub const PCIE_MSI_ADDR_HI: u32 = 0x824;
pub const PCIE_MSI_INTR0_ENABLE: u32 = 0x828;
pub const PCIE_MSI_INTR0_MASK: u32 = 0x82c;
pub const PCIE_MSI_INTR0_STATUS: u32 = 0x830;
pub const MSI_REG_CTRL_BLOCK_SIZE: u32 = 0x0c;

pub const X1_MSI_BANKS: usize = 8;
pub const X1_MSI_VECTORS: u32 = 256;

/// Platform/DT admission inputs for `ImsiReceiver::prepare`.
#[derive(Debug, Clone, Copy)]
pub struct ImsiAdmission {
    pub machine_is_yoga_slim7x: bool,
    pub host_node_matches: bool,
    pub owner_node_matches: bool,
    pub smmu_reserved_v3: bool,
    pub pci_msi_enabled: bool,
    pub has_forbidden_dt_props: bool,
    pub drivers_suppress_bind: bool,
    pub bridge_parent_matches: bool,
    pub bridge_bus_unpublished: bool,
    pub bridge_has_msi_domain: bool,
    pub root_range: (u64, u64),
    pub config_range: (u64, u64),
    pub parf_range: (u64, u64),
    pub parent_irqs: [i32; X1_MSI_BANKS],
    pub global_irq: i32,
}

/// Receipt for the hardware stop phase (`x1_imsi_stop_retained`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImsiStopReceipt {
    pub attempted: bool,
    pub finished: bool,
    pub banks_disabled: u32,
    pub parents_detached: u32,
    pub error: Option<Error>,
}

/// Full monotonic receipt for the receiver lifecycle (`x1_imsi_receipt`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImsiReceipt {
    pub attempted: bool,
    pub retained: bool,
    pub domain_ready: bool,
    pub target_reserved: bool,
    pub global_policy_complete: bool,
    pub associated: bool,
    pub ready: bool,
    pub target: u64,
    pub banks: u32,
    pub vectors: u32,
    pub error: Option<Error>,
    pub step: &'static str,
    pub stop: ImsiStopReceipt,
    pub release_attempted: bool,
    pub released: bool,
    pub release_error: Option<Error>,
}

impl Default for ImsiReceipt {
    fn default() -> Self {
        Self {
            attempted: false,
            retained: false,
            domain_ready: false,
            target_reserved: false,
            global_policy_complete: false,
            associated: false,
            ready: false,
            target: 0,
            banks: 0,
            vectors: 0,
            error: None,
            step: "unattempted",
            stop: ImsiStopReceipt::default(),
            release_attempted: false,
            released: false,
            release_error: None,
        }
    }
}

/// Rust state machine for the active EL1 DWC iMSI-RX receiver.
#[derive(Debug)]
pub struct ImsiReceiver {
    pub receipt: ImsiReceipt,
    pub parents: [i32; X1_MSI_BANKS],
    pub global_irq: i32,
    pub irq_domain_tag: Option<usize>,
    pub target_group: Option<usize>,
    pub target_group_closed: bool,
    pub use_imsi_rx: bool,
    pub bridge_registered: bool,
    pub bridge_bus_published: bool,
    pub bridge_msi_domain: Option<usize>,
    pub active_slot_held: bool,
}

impl Default for ImsiReceiver {
    fn default() -> Self {
        Self {
            receipt: ImsiReceipt::default(),
            parents: [0; X1_MSI_BANKS],
            global_irq: 0,
            irq_domain_tag: None,
            target_group: None,
            target_group_closed: false,
            use_imsi_rx: false,
            bridge_registered: false,
            bridge_bus_published: false,
            bridge_msi_domain: None,
            active_slot_held: false,
        }
    }
}

impl ImsiReceiver {
    /// Admission + retention + DWC MSI setup (`x1_imsi_prepare`).
    #[allow(clippy::too_many_arguments)]
    pub fn prepare<M, I, D, FLive, FRetain, FTarget, FGlobal>(
        &mut self,
        adm: &ImsiAdmission,
        dbi: &mut M,
        irqs: &I,
        dwc: &mut D,
        mut check_live: FLive,
        mut retain: FRetain,
        mut target_check: FTarget,
        mut global_route: FGlobal,
    ) -> Result<()>
    where
        M: Mmio,
        I: IrqOps,
        D: DwcMsiOps,
        FLive: FnMut() -> Result<()>,
        FRetain: FnMut() -> Result<()>,
        FTarget: FnMut(u64) -> Result<()>,
        FGlobal: FnMut(i32) -> Result<()>,
    {
        if self.active_slot_held {
            return Err(Error::Ealready);
        }
        self.active_slot_held = true;
        self.receipt.attempted = true;
        self.receipt.step = "admission";

        let res = (|| -> Result<()> {
            self.admit(adm, irqs)?;

            self.receipt.step = "retain-cold-boot-lifetime";
            retain()?;
            self.receipt.retained = true;

            self.setup(dbi, dwc, &mut check_live, &mut target_check, &mut global_route)
        })();

        if let Err(e) = res {
            self.receipt.error = Some(e);
        }
        res
    }

    fn admit<I: IrqOps>(&mut self, adm: &ImsiAdmission, irqs: &I) -> Result<()> {
        if !adm.machine_is_yoga_slim7x
            || !adm.drivers_suppress_bind
            || !adm.bridge_parent_matches
            || !adm.bridge_bus_unpublished
            || adm.bridge_has_msi_domain
            || !adm.pci_msi_enabled
            || !adm.host_node_matches
            || !adm.owner_node_matches
            || !adm.smmu_reserved_v3
        {
            return Err(Error::Enodev);
        }
        if adm.has_forbidden_dt_props {
            return Err(Error::Ebusy);
        }
        if adm.root_range != (X1_DBI_BASE, X1_DBI_SIZE)
            || adm.config_range != (X1_CFG0_BASE, X1_CFG0_SIZE)
            || adm.parf_range != (X1_PARF_BASE, X1_PARF_SIZE)
        {
            return Err(Error::Einval);
        }

        // Validate all 8 bank parent IRQs + global IRQ for exact GIC SPI, level-high, unused, unique.
        for i in 0..X1_MSI_BANKS {
            let irq = adm.parent_irqs[i];
            self.validate_parent_irq(irqs, irq, X1_MSI_BANK_SPIS[i])?;
            for j in 0..i {
                if self.parents[j] == irq {
                    return Err(Error::Einval);
                }
            }
            self.parents[i] = irq;
        }
        self.validate_parent_irq(irqs, adm.global_irq, X1_GLOBAL_SPI)?;
        for j in 0..X1_MSI_BANKS {
            if self.parents[j] == adm.global_irq {
                return Err(Error::Einval);
            }
        }
        self.global_irq = adm.global_irq;
        Ok(())
    }

    fn validate_parent_irq<I: IrqOps>(&self, irqs: &I, irq: i32, spi: u32) -> Result<()> {
        if irq <= 0 {
            return Err(Error::Einval);
        }
        let desc = irqs.describe(irq).ok_or(Error::Ebusy)?;
        if !desc.intc_matches
            || desc.hwirq != spi + GIC_SPI_HWIRQ_OFFSET
            || desc.trigger_type != IRQ_TYPE_LEVEL_HIGH
            || desc.has_action
            || desc.handler_data_tag != 0
        {
            return Err(Error::Ebusy);
        }
        Ok(())
    }

    fn setup<M, D, FLive, FTarget, FGlobal>(
        &mut self,
        dbi: &mut M,
        dwc: &mut D,
        check_live: &mut FLive,
        target_check: &mut FTarget,
        global_route: &mut FGlobal,
    ) -> Result<()>
    where
        M: Mmio,
        D: DwcMsiOps,
        FLive: FnMut() -> Result<()>,
        FTarget: FnMut(u64) -> Result<()>,
        FGlobal: FnMut(i32) -> Result<()>,
    {
        self.receipt.step = "initial-fence";
        check_live()?;
        if dbi.read32(0)? != X1_ROOT_VENDOR_DEVICE {
            return Err(Error::Ebusy);
        }

        self.receipt.step = "mask-eight-banks";
        for i in 0..X1_MSI_BANKS {
            let off = (i as u32) * MSI_REG_CTRL_BLOCK_SIZE;
            check_live()?;
            dbi.write32_checked(PCIE_MSI_INTR0_MASK + off, u32::MAX)?;
            if dbi.read32(PCIE_MSI_INTR0_STATUS + off)? != 0 {
                return Err(Error::Ebusy);
            }
        }

        self.receipt.step = "dw-msi-host-init";
        check_live()?;
        let group = dwc.devres_open_group()?;
        self.target_group = Some(group);
        let init_res = dwc.dw_msi_host_init(X1_CFG0_BASE, X1_MSI_VECTORS);
        dwc.devres_close_group(group);
        self.target_group_closed = true;
        let (domain_tag, target_dma, actual_parents) = init_res?;

        self.irq_domain_tag = Some(domain_tag);
        self.receipt.domain_ready = true;
        self.receipt.target_reserved = true;
        self.receipt.target = target_dma;
        self.receipt.banks = X1_MSI_BANKS as u32;
        self.receipt.vectors = X1_MSI_VECTORS;

        if actual_parents != self.parents {
            return Err(Error::Einval);
        }
        if domain_tag == 0
            || target_dma == u64::MAX
            || (target_dma & 7) != 0
            || (target_dma >= X1_DBI_BASE && target_dma < X1_DBI_BASE + 0x1000_0000)
        {
            return Err(Error::Einval);
        }
        target_check(target_dma)?;

        self.receipt.step = "dw-msi-register-init";
        check_live()?;
        self.use_imsi_rx = true;
        dwc.dw_msi_init(dbi, target_dma)?;
        if dbi.read32(PCIE_MSI_ADDR_LO)? != (target_dma as u32)
            || dbi.read32(PCIE_MSI_ADDR_HI)? != ((target_dma >> 32) as u32)
        {
            return Err(Error::Eio);
        }
        for i in 0..X1_MSI_BANKS {
            let off = (i as u32) * MSI_REG_CTRL_BLOCK_SIZE;
            if dbi.read32(PCIE_MSI_INTR0_MASK + off)? != u32::MAX
                || dbi.read32(PCIE_MSI_INTR0_ENABLE + off)? != u32::MAX
                || dbi.read32(PCIE_MSI_INTR0_STATUS + off)? != 0
            {
                return Err(Error::Eio);
            }
        }

        self.receipt.step = "global-route-policy";
        check_live()?;
        global_route(self.global_irq)?;
        self.receipt.global_policy_complete = true;

        self.receipt.step = "bridge-domain";
        check_live()?;
        self.bridge_msi_domain = Some(domain_tag);
        self.receipt.associated = true;
        self.receipt.ready = true;
        self.receipt.step = "receiver-ready-no-endpoint-dma-proof";
        Ok(())
    }

    /// Phase 1 retirement: mask & disable all 8 DBI banks, then detach all 8
    /// parent chained handlers (`x1_imsi_stop_retained`).
    pub fn stop_retained<M, I, D>(
        &mut self,
        dbi: &mut M,
        irqs: &mut I,
        dwc: &D,
        expected_handler_tag: usize,
    ) -> Result<()>
    where
        M: Mmio,
        I: IrqOps,
        D: DwcMsiOps,
    {
        if self.receipt.stop.attempted {
            return Err(Error::Ealready);
        }
        if !self.receipt.ready
            || self.receipt.error.is_some()
            || !self.receipt.retained
            || !self.receipt.associated
            || !self.receipt.domain_ready
            || !self.receipt.target_reserved
            || self.irq_domain_tag.is_none()
            || !self.use_imsi_rx
            || self.receipt.vectors != X1_MSI_VECTORS
            || self.receipt.banks != X1_MSI_BANKS as u32
        {
            return Err(Error::Eperm);
        }

        for &irq in &self.parents {
            let desc = irqs.describe(irq).ok_or(Error::Eperm)?;
            if irq <= 0 || desc.handler_data_tag != expected_handler_tag {
                return Err(Error::Eperm);
            }
        }

        // PCI core must have removed every child mapping first.
        if !dwc.msi_irq_in_use_empty() {
            return Err(Error::Eperm);
        }

        self.receipt.stop.attempted = true;
        let mut bank_err: Option<Error> = None;

        for i in 0..X1_MSI_BANKS {
            let off = (i as u32) * MSI_REG_CTRL_BLOCK_SIZE;
            if let Err(e) = dbi
                .write32_checked(PCIE_MSI_INTR0_MASK + off, u32::MAX)
                .and_then(|_| dbi.write32_checked(PCIE_MSI_INTR0_ENABLE + off, 0))
            {
                bank_err = Some(e);
                break;
            }
            self.receipt.stop.banks_disabled += 1;
        }

        // Detach all 8 parents outside the bank lock, even after a bank readback error.
        let mut final_err = bank_err;
        for &irq in &self.parents {
            irqs.disable_irq(irq);
            irqs.detach_chained_handler(irq);
            let still_attached = irqs
                .describe(irq)
                .map(|d| d.handler_data_tag != 0)
                .unwrap_or(true);
            if still_attached {
                final_err = Some(Error::Eio);
            } else {
                self.receipt.stop.parents_detached += 1;
            }
        }

        self.receipt.stop.error = final_err;
        self.receipt.stop.finished = final_err.is_none();
        match final_err {
            None => Ok(()),
            Some(e) => Err(e),
        }
    }

    /// Phase 2 retirement: disassociate bridge MSI domain, free DWC software
    /// IRQ objects, and release the closed devres target group (`x1_imsi_release_stopped`).
    pub fn release_stopped<I, D, FStopped>(
        &mut self,
        irqs: &I,
        dwc: &mut D,
        mut check_stopped: FStopped,
    ) -> Result<()>
    where
        I: IrqOps,
        D: DwcMsiOps,
        FStopped: FnMut() -> Result<()>,
    {
        if self.receipt.release_attempted {
            return Err(Error::Ealready);
        }
        let domain_tag = match self.irq_domain_tag {
            Some(t) => t,
            None => return Err(Error::Eperm),
        };
        let group = match self.target_group {
            Some(g) if self.target_group_closed => g,
            _ => return Err(Error::Eperm),
        };

        if !self.receipt.ready
            || self.receipt.error.is_some()
            || !self.receipt.retained
            || !self.receipt.associated
            || !self.receipt.domain_ready
            || !self.receipt.target_reserved
            || !self.receipt.stop.attempted
            || !self.receipt.stop.finished
            || self.receipt.stop.error.is_some()
            || self.receipt.stop.banks_disabled != X1_MSI_BANKS as u32
            || self.receipt.stop.parents_detached != X1_MSI_BANKS as u32
            || !dwc.msi_irq_in_use_empty()
            || self.bridge_bus_published
            || self.bridge_registered
            || self.bridge_msi_domain != Some(domain_tag)
        {
            return Err(Error::Eperm);
        }

        for &irq in &self.parents {
            let desc = irqs.describe(irq).ok_or(Error::Eperm)?;
            if irq <= 0 || desc.handler_data_tag != 0 || desc.has_action {
                return Err(Error::Eperm);
            }
        }

        check_stopped()?;

        self.receipt.release_attempted = true;
        self.bridge_msi_domain = None;
        self.receipt.associated = false;

        dwc.dw_msi_free(domain_tag);
        self.irq_domain_tag = None;
        self.use_imsi_rx = false;
        self.receipt.domain_ready = false;
        self.receipt.ready = false;

        // devres_release_group returns the count of non-group resources released;
        // zero cannot prove release of our owned coherent MSI target.
        let released_count = match dwc.devres_release_group(group) {
            Ok(0) => {
                self.receipt.release_error = Some(Error::Enoent);
                return Err(Error::Enoent);
            }
            Ok(n) => n,
            Err(e) => {
                self.receipt.release_error = Some(e);
                return Err(e);
            }
        };
        let _ = released_count;

        self.target_group = None;
        self.receipt.target_reserved = false;
        self.receipt.released = true;
        Ok(())
    }

    /// Phase 3 retirement: clear global active receiver slot (`x1_imsi_retire_context`).
    pub fn retire_context<I, FStopped>(
        &mut self,
        irqs: &I,
        mut check_stopped: FStopped,
    ) -> Result<()>
    where
        I: IrqOps,
        FStopped: FnMut() -> Result<()>,
    {
        if !self.active_slot_held
            || !self.receipt.released
            || self.receipt.release_error.is_some()
            || !self.receipt.stop.finished
            || self.receipt.stop.error.is_some()
            || self.receipt.ready
            || self.receipt.associated
            || self.receipt.domain_ready
            || self.receipt.target_reserved
            || self.irq_domain_tag.is_some()
            || self.target_group.is_some()
            || self.bridge_bus_published
            || self.bridge_registered
        {
            return Err(Error::Eperm);
        }

        for &irq in &self.parents {
            let desc = irqs.describe(irq).ok_or(Error::Eperm)?;
            if irq <= 0 || desc.handler_data_tag != 0 || desc.has_action {
                return Err(Error::Eperm);
            }
        }

        check_stopped()?;
        self.active_slot_held = false;
        Ok(())
    }
}
