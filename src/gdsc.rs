// SPDX-License-Identifier: GPL-2.0-only
//! Qualcomm X1E80100 `gcc_usb4_0_gdsc` power domain & PHY clock selector logic
//! (`drivers/clk/qcom/gcc-x1e80100.c` patches 0010–0013 port).
//!
//! Hardware findings (Yoga Slim 7x, 8–9 October 2026):
//! - `gcc_usb4_0_gdsc` (`0x9f004` / `CFG_GDSCR` `0x9f008`) sticks at `"status stuck at 'off'"`
//!   if powered down while `gcc_usb4_0_phy_sys_clk_src` (`0x9f0e4`) is left on source 2
//!   (PHY PCIe pipe clock), or if powered on while `GCC_PCIE_0_TUNNEL_BCR` is asserted.
//! - Before power-off, move every unheld selector to its PHY-independent source:
//!   `sys`, `dp0`, `dp1` -> source 0 (`zero = true`), `p2rr2p` -> source 2 (`zero = false`).
//! - Refuse with `EBUSY` if any consumer still holds a selector on a PHY clock.
//! - Roll back moved selectors if the underlying GDSC power-off fails.

use crate::error::{Error, Result};
use crate::hal::{Mmio, PhyClkMuxOps};

pub const GCC_USB4_0_GDSCR: u32 = 0x9f004;
pub const GCC_USB4_0_CFG_GDSCR: u32 = 0x9f008;
pub const GCC_USB4_0_PHY_SYS_CLK_SRC: u32 = 0x9f0e4;

pub const GDSCR_PWR_ON_BIT: u32 = 1 << 31;
pub const CFG_GDSCR_PWR_UP_COMPLETE_BIT: u32 = 1 << 16;

/// Expected PHY-independent target state (`zero = true` => source 0, `false` => source 2)
/// for the four USB4 router-0 PHY clock mux selectors.
pub const USB4_0_SELECTOR_TARGETS: [(&str, bool); 4] = [
    ("gcc_usb4_0_phy_sys_clk_src", true),
    ("gcc_usb4_0_phy_dp0_clk_src", true),
    ("gcc_usb4_0_phy_dp1_clk_src", true),
    ("gcc_usb4_0_phy_p2rr2p_pipe_clk_src", false),
];

/// Verifies that `gcc_usb4_0_gdsc` reports powered up (`x1_gcc_usb4_power_on`, patch 0010).
/// Returns `Ok(())` only if both `GDSCR[31]` and `CFG_GDSCR[16]` are set; otherwise `Err(Enodev)`.
pub fn check_gdsc_power_on<M: Mmio>(gcc_regmap: &M) -> Result<()> {
    let gdscr = gcc_regmap.read32(GCC_USB4_0_GDSCR)?;
    let cfg = gcc_regmap.read32(GCC_USB4_0_CFG_GDSCR)?;
    if (gdscr & GDSCR_PWR_ON_BIT) != 0 && (cfg & CFG_GDSCR_PWR_UP_COMPLETE_BIT) != 0 {
        Ok(())
    } else {
        Err(Error::Enodev)
    }
}

/// Moves unheld PHY clock selectors to PHY-independent sources before powering off
/// `gcc_usb4_0_gdsc`, rolling them back if power-off fails (`x1_usb4_0_gdsc_power_off`, patch 0013).
pub fn gdsc_power_off_with_selector_move<C, FOff>(
    mux: &mut C,
    mut raw_gdsc_off: FOff,
) -> Result<()>
where
    C: PhyClkMuxOps,
    FOff: FnMut() -> Result<()>,
{
    // A held selector on a PHY clock means a consumer still runs: stay on.
    for (i, &(_name, want_zero)) in USB4_0_SELECTOR_TARGETS.iter().enumerate() {
        if mux.is_enabled(i) != want_zero && mux.is_prepared(i) {
            return Err(Error::Ebusy);
        }
    }

    let mut moved_mask: u32 = 0;
    let mut err: Option<Error> = None;

    for (i, &(_name, want_zero)) in USB4_0_SELECTOR_TARGETS.iter().enumerate() {
        if mux.is_enabled(i) == want_zero {
            continue;
        }
        mux.set_zero_source(i, want_zero);
        moved_mask |= 1 << i;
        if mux.is_enabled(i) != want_zero {
            err = Some(Error::Eio);
            break;
        }
    }

    if err.is_none() {
        if let Err(e) = raw_gdsc_off() {
            err = Some(e);
        }
    }

    if let Some(e) = err {
        // The domain stays on: restore every selector we moved.
        for (i, &(_name, want_zero)) in USB4_0_SELECTOR_TARGETS.iter().enumerate() {
            if (moved_mask & (1 << i)) != 0 {
                mux.set_zero_source(i, !want_zero);
            }
        }
        return Err(e);
    }

    Ok(())
}
