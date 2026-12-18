// SPDX-License-Identifier: GPL-2.0-only
//! EL1 PCI0 iMSI-RX PARF/global and reserved-target/BAR-window policy
//! (`x1-imsi-policy.c` port).
//!
//! Enables only `PARF_INT_MSI_DEV_0_7` (`GENMASK(30, 23)`) in `PARF_INT_ALL_MASK`
//! (`0x22c`), keeps the separate global GIC IRQ (SPI 167, hwirq 199) disabled and
//! unrequested at every boundary, preserves `PARF_INT_ALL_LINK_UP` (`BIT(13)`)
//! without acknowledging status, and rejects any reserved MSI target overlapping
//! either CPU or bus ranges of the host bridge's memory windows.

use crate::error::{Error, Result};
use crate::hal::{
    BridgeWindow, IrqOps, Mmio, ResourceType, GIC_SPI_HWIRQ_OFFSET, IRQ_TYPE_LEVEL_HIGH,
};

pub const PARF_BASE: u64 = 0x01c2_8000;
pub const PARF_SIZE: u64 = 0x8000;
pub const PARF_INT_ALL_STATUS: u32 = 0x224;
pub const PARF_INT_ALL_MASK: u32 = 0x22c;

/// `GENMASK(30, 23)` — PARF_INT_MSI_DEV_0_7.
pub const PARF_MSI_BANKS_MASK: u32 = 0x7f80_0000;
/// `BIT(13)` — PARF_INT_ALL_LINK_UP (expected after training; preserved, never acked).
pub const PARF_LINK_UP_BIT: u32 = 1 << 13;

/// Global GIC SPI assigned to PCI0 on Lenovo Yoga Slim 7x.
pub const GLOBAL_GIC_SPI: u32 = 167;

/// Platform admission descriptors checked before touching PARF or target policy.
#[derive(Debug, Clone, Copy)]
pub struct PolicyAdmission {
    pub machine_is_yoga_slim7x: bool,
    pub host_node_matches: bool,
    pub owner_node_matches: bool,
    pub bridge_parent_matches: bool,
    pub bridge_bus_unpublished: bool,
    pub drivers_suppress_bind: bool,
    pub parf_start: u64,
    pub parf_size: u64,
    pub pdev_pm_active: bool,
    pub owner_pm_active: bool,
    pub expected_global_irq: i32,
}

/// Receipt and monotonic one-shot state of the iMSI-RX policy checks.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImsiPolicyState {
    pub global_attempted: bool,
    pub global_ready: bool,
    pub global_error: Option<Error>,
    pub mask_write_issued: bool,
    pub mask_write_returned: bool,
    pub status_before: u32,
    pub status_after: u32,
    pub mask_before: u32,
    pub mask_after: u32,

    pub target_attempted: bool,
    pub target_ready: bool,
    pub target_error: Option<Error>,
    pub target: u64,
    pub memory_windows: u32,
}

fn check_live<F: FnMut() -> Result<()>>(
    adm: &PolicyAdmission,
    check_live_fn: &mut F,
) -> Result<()> {
    check_live_fn()?;
    if !adm.pdev_pm_active || !adm.owner_pm_active {
        return Err(Error::Ehostdown);
    }
    Ok(())
}

fn check_admit<F: FnMut() -> Result<()>>(
    adm: &PolicyAdmission,
    check_live_fn: &mut F,
) -> Result<()> {
    if !adm.machine_is_yoga_slim7x
        || !adm.bridge_parent_matches
        || !adm.bridge_bus_unpublished
        || !adm.drivers_suppress_bind
        || !adm.host_node_matches
        || !adm.owner_node_matches
        || adm.parf_start != PARF_BASE
        || adm.parf_size != PARF_SIZE
    {
        return Err(Error::Enodev);
    }
    check_live(adm, check_live_fn)
}

fn check_global_idle<I: IrqOps, F: FnMut() -> Result<()>>(
    adm: &PolicyAdmission,
    irqs: &I,
    global_irq: i32,
    check_live_fn: &mut F,
) -> Result<()> {
    check_live(adm, check_live_fn)?;
    if global_irq <= 0 || adm.expected_global_irq != global_irq {
        return Err(Error::Einval);
    }
    let desc = irqs.describe(global_irq).ok_or(Error::Ebusy)?;
    if !desc.intc_matches
        || desc.hwirq != GLOBAL_GIC_SPI + GIC_SPI_HWIRQ_OFFSET
        || desc.trigger_type != IRQ_TYPE_LEVEL_HIGH
        || !desc.disabled
        || desc.has_action
        || desc.handler_data_tag != 0
    {
        return Err(Error::Ebusy);
    }
    Ok(())
}

/// Applies the bounded PARF global-mask policy (`x1_imsi_policy_global`).
pub fn apply_global_policy<M, I, F>(
    state: &mut ImsiPolicyState,
    adm: &PolicyAdmission,
    parf: &mut M,
    irqs: &I,
    global_irq: i32,
    mut check_live_fn: F,
) -> Result<()>
where
    M: Mmio,
    I: IrqOps,
    F: FnMut() -> Result<()>,
{
    if state.global_attempted {
        return Err(Error::Ealready);
    }
    state.global_attempted = true;

    let res = (|| -> Result<()> {
        check_admit(adm, &mut check_live_fn)?;
        check_global_idle(adm, irqs, global_irq, &mut check_live_fn)?;

        state.status_before = parf.read32(PARF_INT_ALL_STATUS)?;
        if (state.status_before & !PARF_LINK_UP_BIT) != 0 {
            return Err(Error::Ebusy);
        }

        check_global_idle(adm, irqs, global_irq, &mut check_live_fn)?;
        state.mask_before = parf.read32(PARF_INT_ALL_MASK)?;
        if state.mask_before == u32::MAX {
            return Err(Error::Eio);
        }

        let desired = state.mask_before | PARF_MSI_BANKS_MASK;
        if desired == u32::MAX {
            // Refuse an indistinguishable all-ones readback.
            return Err(Error::Eio);
        }

        check_global_idle(adm, irqs, global_irq, &mut check_live_fn)?;
        if desired != state.mask_before {
            state.mask_write_issued = true;
            parf.write32(PARF_INT_ALL_MASK, desired)?;
            state.mask_write_returned = true;
        }

        // Same-address readback flushes the sole possible write.
        state.mask_after = parf.read32(PARF_INT_ALL_MASK)?;
        if state.mask_after != desired {
            return Err(Error::Eio);
        }

        check_global_idle(adm, irqs, global_irq, &mut check_live_fn)?;
        state.status_after = parf.read32(PARF_INT_ALL_STATUS)?;
        if (state.status_after & !PARF_LINK_UP_BIT) != 0 {
            return Err(Error::Ebusy);
        }

        check_global_idle(adm, irqs, global_irq, &mut check_live_fn)?;
        state.global_ready = true;
        Ok(())
    })();

    if let Err(e) = res {
        state.global_error = Some(e);
    }
    res
}

/// Validates that the DWC reserved 8-byte MSI target does not overlap any
/// bridge memory window in either bus or CPU address space (`x1_imsi_policy_target`).
pub fn check_target_policy<F>(
    state: &mut ImsiPolicyState,
    adm: &PolicyAdmission,
    windows: &[BridgeWindow],
    target: u64,
    mut check_live_fn: F,
) -> Result<()>
where
    F: FnMut() -> Result<()>,
{
    if state.target_attempted {
        return Err(Error::Ealready);
    }
    state.target_attempted = true;
    state.target = target;

    let res = (|| -> Result<()> {
        check_admit(adm, &mut check_live_fn)?;

        // DWC reserved sizeof(u64). Zero is a legitimate reserved DMA address;
        // reject misalignment or wrap only.
        if (target & 7) != 0 || target > u64::MAX - 7 {
            return Err(Error::Einval);
        }
        let end = target + 7;

        if windows.len() > 16 {
            return Err(Error::Einval);
        }

        for win in windows {
            if win.kind == ResourceType::Bus {
                continue;
            }
            if win.kind != ResourceType::Mem || win.end < win.start || win.offset > win.start {
                return Err(Error::Einval);
            }
            let bus_start = win.start - win.offset;
            let bus_end = win.end - win.offset;
            state.memory_windows += 1;

            if (target <= bus_end && end >= bus_start) || (target <= win.end && end >= win.start) {
                return Err(Error::Erange);
            }
        }

        if state.memory_windows == 0 {
            return Err(Error::Enodev);
        }

        check_live(adm, &mut check_live_fn)?;
        state.target_ready = true;
        Ok(())
    })();

    if let Err(e) = res {
        state.target_error = Some(e);
    }
    res
}
