// SPDX-License-Identifier: GPL-2.0-only
//! Hardware Abstraction Layer (HAL) traits for the Yoga Slim 7x USB4 stack.
//!
//! Keeping MMIO, IRQ, DWC MSI, GCC clock/GDSC, reset, and runtime-PM operations
//! behind `#![no_std]` traits allows the exact same driver state machines to:
//! 1. Compile as a Rust-for-Linux kernel module (`--cfg kernel`), and
//! 2. Run full deterministic unit tests on the host (`cargo test`).

use crate::error::{Error, Result};

/// GIC SPI base offset (hwirq = spi + 32 on ARM GICv3).
pub const GIC_SPI_HWIRQ_OFFSET: u32 = 32;

/// IRQ trigger type matching `IRQ_TYPE_LEVEL_HIGH`.
pub const IRQ_TYPE_LEVEL_HIGH: u32 = 4;

/// Type-C cable orientation reported by the port switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypecOrientation {
    None,
    Normal,
    Reverse,
}

/// Resource type for PCI host bridge aperture windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceType {
    Bus,
    Mem,
    Io,
    Other,
}

/// A single PCI host bridge resource window (CPU range + bus offset).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeWindow {
    pub kind: ResourceType,
    pub start: u64,
    pub end: u64,
    pub offset: u64,
}

/// Platform MMIO register access with optional liveness check.
pub trait Mmio {
    fn read32(&self, offset: u32) -> Result<u32>;
    fn write32(&mut self, offset: u32, value: u32) -> Result<()>;

    /// Writes `value` to `offset` and verifies exact same-address readback.
    fn write32_checked(&mut self, offset: u32, value: u32) -> Result<()> {
        self.write32(offset, value)?;
        let got = self.read32(offset)?;
        if got == value {
            Ok(())
        } else {
            Err(Error::Eio)
        }
    }
}

/// Snapshot of a Linux IRQ descriptor used by admission and retirement checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IrqDescriptor {
    pub irq: i32,
    pub hwirq: u32,
    pub trigger_type: u32,
    pub disabled: bool,
    pub has_action: bool,
    pub handler_data_tag: usize,
    pub intc_matches: bool,
}

/// Platform IRQ inspection and chained-handler teardown operations.
pub trait IrqOps {
    fn describe(&self, irq: i32) -> Option<IrqDescriptor>;
    fn disable_irq(&mut self, irq: i32);
    fn detach_chained_handler(&mut self, irq: i32);
}

/// DesignWare PCIe internal MSI receiver (`dw_pcie_msi_*`) & devres group ops.
pub trait DwcMsiOps {
    fn devres_open_group(&mut self) -> Result<usize>;
    fn devres_close_group(&mut self, group: usize);
    /// Returns the count of non-group resources released (must be > 0).
    fn devres_release_group(&mut self, group: usize) -> Result<usize>;

    /// Mirrors `dw_pcie_msi_host_init(pp)`. Returns `(irq_domain_tag, msi_target_dma, parent_irqs)`.
    fn dw_msi_host_init(&mut self, cfg0_base: u64, num_vectors: u32) -> Result<(usize, u64, [i32; 8])>;
    /// Mirrors `dw_pcie_msi_init(pp)`.
    fn dw_msi_init(&mut self, dbi: &mut dyn Mmio, target: u64) -> Result<()>;
    /// Mirrors `dw_pcie_free_msi(pp)`. Software IRQ objects only; never touches DBI.
    fn dw_msi_free(&mut self, domain_tag: usize);
    /// Mirrors `bitmap_empty(pp->msi_irq_in_use, pp->num_vectors)`.
    fn msi_irq_in_use_empty(&self) -> bool;
}

/// Hardware reset control for both the 11 router-0 MISC resets and `GCC_PCIE_0_TUNNEL_BCR`.
pub trait ResetOps {
    /// Reads the 11-bit bitmask (`GENMASK(10, 0)`) of router-0 MISC reset requests.
    fn read_router_reset_state(&self) -> Result<u32>;
    /// Asserts all 11 router-0 MISC resets. Returns number of resets asserted.
    fn assert_router_resets(&mut self) -> Result<u32>;
    /// Deasserts all 11 router-0 MISC resets. Returns number of resets released.
    fn deassert_router_resets(&mut self) -> Result<u32>;
    /// Asserts `GCC_PCIE_0_TUNNEL_BCR`.
    fn assert_tunnel_bcr(&mut self) -> Result<()>;
    /// Deasserts `GCC_PCIE_0_TUNNEL_BCR` (caller waits 5 ms to settle).
    fn deassert_tunnel_bcr(&mut self) -> Result<()>;
}

/// Qualcomm GCC PHY clock mux selector (`clk_regmap_phy_mux_ops`).
pub trait PhyClkMuxOps {
    fn is_enabled(&self, index: usize) -> bool;
    fn is_prepared(&self, index: usize) -> bool;
    fn set_zero_source(&mut self, index: usize, zero: bool);
}

/// Runtime PM & generic power domain (`gcc_usb4_0_gdsc`) operations.
pub trait PmRuntimeOps {
    fn is_active(&self) -> bool;
    fn get_noresume(&mut self);
    fn resume_and_get(&mut self) -> Result<()>;
    fn put_sync(&mut self) -> Result<()>;
}

/// Connection Manager (CM) transport queries for Omarchy event drain and hold.
pub trait CmOps {
    fn events_pending(&self) -> u32;
    fn hold_pcie_tunnel(&mut self, router_uid: u64) -> Result<()>;
    fn ctl_is_idle(&self) -> bool;
    fn sleep_ms(&mut self, ms: u32) -> Result<()>;
    fn now_ms(&self) -> u64;
}
