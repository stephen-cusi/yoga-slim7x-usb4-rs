// SPDX-License-Identifier: GPL-2.0-only
//! Kbuild entry for the optional Qualcomm USB4 Rust guards.
//! Part of thunderbolt_qcom, not a separately registered platform driver.

extern crate kernel;

#[allow(dead_code, missing_docs, unreachable_pub)]
#[path = "yoga_rust/error.rs"]
mod error;
#[allow(dead_code, missing_docs, unreachable_pub)]
#[path = "yoga_rust/firmware.rs"]
mod firmware;
#[allow(unreachable_pub)]
#[path = "yoga_rust/kernel_abi.rs"]
mod kernel_abi;
