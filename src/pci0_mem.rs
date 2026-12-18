// SPDX-License-Identifier: GPL-2.0-only
//! Outbound PCI0 MEM ATU region-1 preparation (`x1-pci0-mem.h` port).
//!
//! Configures DesignWare outbound ATU region 1 (`0x1200..=0x1220`) as a fixed
//! 256 MiB 1:1 CPU==PCI aperture (`0x4000_0000..=0x4fff_ffff`) while keeping
//! region 0 (fixed CFG0) untouched. Performs alias readback before issuing the
//! single enable write (`0x8000_0000`) and polls up to 5×10 ms for confirmation.

use crate::error::{Error, Result};
use crate::hal::Mmio;

pub const OB1_REGION_CTRL1: u32 = 0x1200;
pub const OB1_REGION_CTRL2: u32 = 0x1204;
pub const OB1_LOWER_BASE: u32 = 0x1208;
pub const OB1_UPPER_BASE: u32 = 0x120c;
pub const OB1_LIMIT: u32 = 0x1210;
pub const OB1_LOWER_TARGET: u32 = 0x1214;
pub const OB1_UPPER_TARGET: u32 = 0x1218;
pub const OB1_UPPER_LIMIT: u32 = 0x1220;

pub const OB1_ENABLE_BIT: u32 = 0x8000_0000;

const OB1_WORDS: [(u32, u32); 7] = [
    (OB1_LOWER_BASE, 0x4000_0000),
    (OB1_UPPER_BASE, 0),
    (OB1_LIMIT, 0x4fff_ffff),
    (OB1_UPPER_LIMIT, 0),
    (OB1_LOWER_TARGET, 0x4000_0000),
    (OB1_UPPER_TARGET, 0),
    (OB1_REGION_CTRL1, 0),
];

/// Validated state receipt for the one-shot outbound MEM ATU setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemState {
    pub attempted: bool,
    pub enable_issued: bool,
    pub complete: bool,
    pub writes: u32,
    pub error: Option<Error>,
    pub step: &'static str,
}

impl Default for MemState {
    fn default() -> Self {
        Self {
            attempted: false,
            enable_issued: false,
            complete: false,
            writes: 0,
            error: None,
            step: "unattempted",
        }
    }
}

/// Validates that `offset` belongs strictly to outbound ATU region 1.
#[inline]
pub const fn is_valid_ob1_offset(offset: u32) -> bool {
    matches!(
        offset,
        OB1_REGION_CTRL1
            | OB1_REGION_CTRL2
            | OB1_LOWER_BASE
            | OB1_UPPER_BASE
            | OB1_LIMIT
            | OB1_LOWER_TARGET
            | OB1_UPPER_TARGET
            | OB1_UPPER_LIMIT
    )
}

fn read_checked<M: Mmio, F: FnMut() -> Result<()>>(
    io: &M,
    check_live: &mut F,
    offset: u32,
) -> Result<u32> {
    if !is_valid_ob1_offset(offset) {
        return Err(Error::Einval);
    }
    check_live()?;
    io.read32(offset)
}

fn expect_reg<M: Mmio, F: FnMut() -> Result<()>>(
    io: &M,
    check_live: &mut F,
    offset: u32,
    expected: u32,
) -> Result<()> {
    let got = read_checked(io, check_live, offset)?;
    if got == expected {
        Ok(())
    } else {
        Err(Error::Eio)
    }
}

fn set_reg<M: Mmio, F: FnMut() -> Result<()>>(
    io: &mut M,
    state: &mut MemState,
    check_live: &mut F,
    offset: u32,
    value: u32,
) -> Result<()> {
    if !is_valid_ob1_offset(offset) {
        return Err(Error::Einval);
    }
    check_live()?;
    state.writes += 1;
    io.write32(offset, value)?;
    expect_reg(io, check_live, offset, value)
}

/// Programs and enables PCI0 outbound ATU region 1 exactly once.
pub fn prepare_outbound_mem<M, F, D>(
    io: &mut M,
    state: &mut MemState,
    mut check_live: F,
    mut delay_ms: D,
) -> Result<()>
where
    M: Mmio,
    F: FnMut() -> Result<()>,
    D: FnMut(u32) -> Result<()>,
{
    if state.attempted {
        return Err(Error::Ealready);
    }
    state.attempted = true;

    let res = (|| -> Result<()> {
        state.step = "mem-inactive-ob1";
        expect_reg(io, &mut check_live, OB1_REGION_CTRL2, 0)?;

        state.step = "mem-program-ob1";
        for &(off, val) in &OB1_WORDS {
            set_reg(io, state, &mut check_live, off, val)?;
        }

        // Detect register aliasing before issuing the single enable write.
        for &(off, val) in &OB1_WORDS {
            expect_reg(io, &mut check_live, off, val)?;
        }
        expect_reg(io, &mut check_live, OB1_REGION_CTRL2, 0)?;

        state.step = "mem-enable-ob1";
        check_live()?;
        state.enable_issued = true;
        state.writes += 1;
        io.write32(OB1_REGION_CTRL2, OB1_ENABLE_BIT)?;

        for attempt in 0..5 {
            let value = read_checked(io, &mut check_live, OB1_REGION_CTRL2)?;
            if value == OB1_ENABLE_BIT {
                break;
            }
            if value != 0 {
                return Err(Error::Eio);
            }
            if attempt == 4 {
                return Err(Error::Etimedout);
            }
            delay_ms(10)?;
        }

        state.step = "mem-final-readback";
        for &(off, val) in &OB1_WORDS {
            expect_reg(io, &mut check_live, off, val)?;
        }
        expect_reg(io, &mut check_live, OB1_REGION_CTRL2, OB1_ENABLE_BIT)?;

        state.complete = true;
        state.step = "mem-ready-not-endpoint-dma-proof";
        Ok(())
    })();

    if let Err(e) = res {
        state.error = Some(e);
    }
    res
}
