// SPDX-License-Identifier: GPL-2.0-only
//! X1 PCI0 host/tunnel lifecycle, early root-port fixup, config fence,
//! pulled-drive protection, and tunnel BCR release (`qcom-usb4-x1-pcie.c` &
//! `root-port-fixup.c` port).

use crate::error::{Error, Result};
use crate::hal::{DwcMsiOps, IrqOps, Mmio, ResetOps};
use crate::imsi::{ImsiReceipt, ImsiReceiver};
use crate::pci0_mem::MemState;

pub const PCI_VENDOR_ID_QCOM: u16 = 0x17cb;
pub const PCI_DEVICE_ID_QCOM_X1_PCI0_ROOT: u16 = 0x0111;
pub const PCI_CLASS_BRIDGE_PCI_NORMAL: u32 = 0x060400;
pub const PCI_CLASS_UNASSIGNED_FF: u32 = 0xff0000;

/// Metadata of a PCI root port inspected by the early PCI fixup (`root-port-fixup.c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootPortInfo {
    pub machine_is_yoga_slim7x: bool,
    pub is_root_bus: bool,
    pub domain_nr: u32,
    pub bus_nr: u8,
    pub devfn: u8,
    pub vendor: u16,
    pub device: u16,
    pub is_bridge_hdr: bool,
    pub multifunction: bool,
    pub is_pcie_root_port: bool,
    pub host_node_matches: bool,
    pub class: u32,
    pub no_msi: bool,
}

/// Applies the built-in early root-port fixup (`qcom_yoga_x1_pci0_fixup`).
/// Returns `true` if the fixup matched and updated `class` and `no_msi`.
pub fn apply_root_port_fixup(dev: &mut RootPortInfo) -> bool {
    if !dev.machine_is_yoga_slim7x
        || !dev.is_root_bus
        || dev.domain_nr != 0
        || dev.bus_nr != 0
        || dev.devfn != 0
        || dev.vendor != PCI_VENDOR_ID_QCOM
        || dev.device != PCI_DEVICE_ID_QCOM_X1_PCI0_ROOT
        || !dev.is_bridge_hdr
        || dev.multifunction
        || !dev.is_pcie_root_port
        || !dev.host_node_matches
        || (dev.class != PCI_CLASS_UNASSIGNED_FF && dev.class != PCI_CLASS_BRIDGE_PCI_NORMAL)
    {
        return false;
    }

    dev.class = PCI_CLASS_BRIDGE_PCI_NORMAL;
    dev.no_msi = true;
    true
}

/// Monotonic state for the PCI0 tunnel/endpoint/platform lifecycle (`x1_pcie_state`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PcieState {
    pub prepared: bool,
    pub general: bool,
    pub host_published: bool,
    pub nvme_bound: bool,

    // Omarchy flavor: normal Eject removal vs pulled without Eject.
    pub endpoint_remove_attempted: bool,
    pub endpoint_removed: bool,
    pub endpoint_remove_error: Option<Error>,
    pub pulled: bool,

    // Monotonic config admission fence; once closed, no config access reaches hardware.
    pub config_fenced: bool,

    pub pci_retire_attempted: bool,
    pub pci_retired: bool,
    pub pci_retire_error: Option<Error>,

    pub platform_retire_attempted: bool,
    pub platform_reset: bool,
    pub platform_retired: bool,
    pub platform_retire_error: Option<Error>,

    pub receiver: ImsiReceipt,
    pub mem: MemState,
}

/// Controller for PCI0 tunnel retirement and `GCC_PCIE_0_TUNNEL_BCR` ownership.
#[derive(Debug, Default)]
pub struct PcieController {
    pub state: PcieState,
    pub receiver: ImsiReceiver,
    /// True while a context owns active PCI0 resources (prevents premature reset release).
    pub context_active: bool,
    /// Mirrors `x1_pcie_reset_held`: true after retirement asserts `GCC_PCIE_0_TUNNEL_BCR`.
    pub tunnel_reset_held: bool,
}

impl PcieController {
    /// Checks whether a PCI configuration-space read/write is permitted.
    /// Returns `Err(Enodev)` once fenced or after a surprise pull (`pulled == true`).
    #[inline]
    pub fn check_config_access(&self) -> Result<()> {
        if self.state.config_fenced || self.state.pulled {
            Err(Error::Enodev)
        } else {
            Ok(())
        }
    }

    /// Idempotently marks the endpoint as physically pulled (`qcom_usb4_x1_mark_pulled`, patch 0008).
    /// From this point onward, no config access or endpoint MMIO may reach the gone device.
    #[inline]
    pub fn mark_pulled(&mut self) {
        if self.state.general && self.state.host_published {
            self.state.pulled = true;
            self.state.config_fenced = true;
        }
    }

    /// Omarchy flavor normal Eject removal before the fence (`qcom_usb4_x1_general_remove`, patch 0002).
    pub fn general_remove<FRemove>(&mut self, mut remove_endpoint: FRemove) -> Result<()>
    where
        FRemove: FnMut() -> Result<()>,
    {
        if !self.state.general || !self.state.host_published || self.state.pulled {
            return Err(Error::Eperm);
        }
        if self.state.endpoint_remove_attempted {
            return Err(Error::Ealready);
        }
        self.state.endpoint_remove_attempted = true;
        let res = remove_endpoint();
        match res {
            Ok(()) => {
                self.state.endpoint_removed = true;
                self.state.nvme_bound = false;
                Ok(())
            }
            Err(e) => {
                self.state.endpoint_remove_error = Some(e);
                Err(e)
            }
        }
    }

    /// Omarchy flavor PCI removal after a surprise pull (`qcom_usb4_x1_pulled_remove`, patch 0008).
    /// Hardware is already fenced (`pulled == true && config_fenced == true`), so the
    /// removal callback tears down Linux PCI/NVMe software state without touching gone MMIO.
    pub fn pulled_remove<FRemove>(&mut self, mut remove_endpoint_sw_only: FRemove) -> Result<()>
    where
        FRemove: FnMut() -> Result<()>,
    {
        if !self.state.general || !self.state.pulled || !self.state.config_fenced {
            return Err(Error::Eperm);
        }
        if self.state.endpoint_remove_attempted {
            return Err(Error::Ealready);
        }
        self.state.endpoint_remove_attempted = true;
        let res = remove_endpoint_sw_only();
        match res {
            Ok(()) => {
                self.state.endpoint_removed = true;
                self.state.nvme_bound = false;
                Ok(())
            }
            Err(e) => {
                self.state.endpoint_remove_error = Some(e);
                Err(e)
            }
        }
    }

    /// Closes the monotonic config fence, stops the retained iMSI-RX receiver,
    /// and executes the tunnel-stop action (`qcom_usb4_x1_fence_and_quiesce`).
    pub fn fence_and_quiesce<M, I, D, FAction>(
        &mut self,
        dbi: &mut M,
        irqs: &mut I,
        dwc: &D,
        expected_handler_tag: usize,
        mut tunnel_stop_action: FAction,
    ) -> Result<()>
    where
        M: Mmio,
        I: IrqOps,
        D: DwcMsiOps,
        FAction: FnMut() -> Result<()>,
    {
        self.state.config_fenced = true;
        self.receiver
            .stop_retained(dbi, irqs, dwc, expected_handler_tag)?;
        self.state.receiver = self.receiver.receipt;
        tunnel_stop_action()
    }

    /// Retires the old PCI bus and releases the stopped iMSI-RX domain + target devres group
    /// (`qcom_usb4_x1_retire_pci`).
    pub fn retire_pci<I, D, FRemoveBus, FStopped>(
        &mut self,
        irqs: &I,
        dwc: &mut D,
        mut remove_root_bus: FRemoveBus,
        mut check_stopped: FStopped,
    ) -> Result<()>
    where
        I: IrqOps,
        D: DwcMsiOps,
        FRemoveBus: FnMut() -> Result<()>,
        FStopped: FnMut() -> Result<()>,
    {
        if self.state.pci_retire_attempted {
            return Err(Error::Ealready);
        }
        if !self.state.config_fenced {
            return Err(Error::Eperm);
        }
        self.state.pci_retire_attempted = true;

        let res = (|| -> Result<()> {
            remove_root_bus()?;
            self.receiver.bridge_bus_published = false;
            self.receiver.bridge_registered = false;
            self.receiver.release_stopped(irqs, dwc, &mut check_stopped)?;
            self.state.receiver = self.receiver.receipt;
            self.state.pci_retired = true;
            Ok(())
        })();

        if let Err(e) = res {
            self.state.pci_retire_error = Some(e);
        }
        res
    }

    /// Final platform retirement after an active session (`qcom_usb4_x1_retire_platform`).
    /// Retires the receiver slot, asserts `GCC_PCIE_0_TUNNEL_BCR`, and marks `tunnel_reset_held = true`.
    pub fn retire_platform<I, R, FStopped>(
        &mut self,
        irqs: &I,
        resets: &mut R,
        mut check_stopped: FStopped,
    ) -> Result<()>
    where
        I: IrqOps,
        R: ResetOps,
        FStopped: FnMut() -> Result<()>,
    {
        if self.state.platform_retire_attempted {
            return Err(Error::Ealready);
        }
        if !self.state.pci_retired {
            return Err(Error::Eperm);
        }
        self.state.platform_retire_attempted = true;

        let res = (|| -> Result<()> {
            self.receiver.retire_context(irqs, &mut check_stopped)?;
            resets.assert_tunnel_bcr()?;
            self.tunnel_reset_held = true;
            self.context_active = false;
            self.state.platform_reset = true;
            self.state.platform_retired = true;
            Ok(())
        })();

        if let Err(e) = res {
            self.state.platform_retire_error = Some(e);
        }
        res
    }

    /// Omarchy flavor: retire a PCI0 preparation that never connected or allocated
    /// a bridge/receiver (`qcom_usb4_x1_idle_retire_platform`, patches 0007 & 0014).
    /// Leaves `GCC_PCIE_0_TUNNEL_BCR` asserted on return; caller must call
    /// `release_retired_reset` before `gcc_usb4_0_gdsc` goes off.
    pub fn idle_retire_platform<R, FStopped>(
        &mut self,
        resets: &mut R,
        mut check_stopped: FStopped,
    ) -> Result<()>
    where
        R: ResetOps,
        FStopped: FnMut() -> Result<()>,
    {
        if self.state.platform_retire_attempted {
            return Err(Error::Ealready);
        }
        if !self.state.general || self.state.host_published || self.receiver.receipt.attempted {
            return Err(Error::Eperm);
        }
        self.state.platform_retire_attempted = true;

        let res = (|| -> Result<()> {
            check_stopped()?;
            resets.assert_tunnel_bcr()?;
            self.tunnel_reset_held = true;
            self.context_active = false;
            self.state.platform_reset = true;
            self.state.platform_retired = true;
            Ok(())
        })();

        if let Err(e) = res {
            self.state.platform_retire_error = Some(e);
        }
        res
    }

    /// Releases a held `GCC_PCIE_0_TUNNEL_BCR` (`qcom_usb4_x1_release_retired_reset`,
    /// patches 0012, 0014, 0015) so `gcc_usb4_0_gdsc` never sticks at `"status stuck at 'off'"`
    /// on the next start or system resume.
    pub fn release_retired_reset<R, FDelay>(
        &mut self,
        resets: &mut R,
        mut sleep_ms: FDelay,
    ) -> Result<()>
    where
        R: ResetOps,
        FDelay: FnMut(u32) -> Result<()>,
    {
        if !self.tunnel_reset_held {
            return Ok(());
        }
        if self.context_active {
            // An unretired context still owns the reset.
            return Err(Error::Ebusy);
        }
        resets.deassert_tunnel_bcr()?;
        sleep_ms(5)?;
        self.tunnel_reset_held = false;
        Ok(())
    }
}
