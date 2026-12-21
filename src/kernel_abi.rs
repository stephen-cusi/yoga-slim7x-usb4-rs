// SPDX-License-Identifier: GPL-2.0-only
//! Narrow C ABI used by the Qualcomm USB4 reference driver.
//! All MMIO, IRQ ownership, power and firmware lifetime remain in C.

use crate::error::Error;
use crate::firmware::Firmware;

/// Preflight the immutable Linux firmware buffer before any upload.
/// This is structural validation, not a signature or SHA-256 check.
///
/// # Safety
/// For nonzero valid lengths, data must point to an initialized, immutable
/// allocation of at least len bytes, valid for this synchronous call.
#[no_mangle]
pub unsafe extern "C" fn qcom_yoga_rust_check_firmware(
    data: *const u8, len: usize, ram_size: usize,
) -> i32 {
    if data.is_null() || len == 0 || len > isize::MAX as usize {
        return Error::Einval.to_errno();
    }
    // SAFETY: the C request_firmware_direct owner keeps this allocation alive
    // and immutable until this function returns; invalid scalar lengths are rejected.
    let image = unsafe { core::slice::from_raw_parts(data, len) };
    match Firmware::validate(image, ram_size) {
        Ok(_) => 0,
        Err(e) => e.to_errno(),
    }
}

/// Calculate a safe firmware event-ring byte length, or zero on invalid input.
/// Header and minimum entry sizes come from C sizeof, not a hardcoded layout.
/// Pure, allocation-free and callable from hard IRQ context.
#[no_mangle]
pub extern "C" fn qcom_yoga_rust_ring_size(
    ram_size: usize, data_off: u32, total_entries: u16, entry_size: u16,
    header_size: u32, min_entry_size: u32, buf_limit: u32,
) -> u32 {
    if data_off % 4 != 0 || total_entries == 0 || header_size == 0 ||
        min_entry_size == 0 || u32::from(entry_size) < min_entry_size {
        return 0;
    }
    let Some(size) = u32::from(total_entries).checked_mul(u32::from(entry_size))
        .and_then(|n| n.checked_add(header_size)) else { return 0; };
    if size > buf_limit { return 0; }
    match ram_size.checked_sub(data_off as usize) {
        Some(remaining) if size as usize <= remaining => size,
        _ => 0,
    }
}

/// Return the pending count for a ring snapshot, or negative errno.
/// Equal indices mean zero new entries; firmware overflow detection remains C.
#[no_mangle]
pub extern "C" fn qcom_yoga_rust_ring_pending(total: u16, old: u32, new: u32) -> i32 {
    let total = u32::from(total);
    if total == 0 || old >= total || new >= total {
        return Error::Einval.to_errno();
    }
    let count = if new >= old { new - old } else { total - old + new };
    count as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn firmware_abi_valid_and_bad_tail() {
        let image = [0u8,0,0,0,1,0,0,0,42,0,0,0];
        // SAFETY: fixed initialized arrays stay alive throughout each call.
        assert_eq!(unsafe { qcom_yoga_rust_check_firmware(image.as_ptr(), image.len(), 4) }, 0);
        assert_eq!(unsafe { qcom_yoga_rust_check_firmware(image.as_ptr(), image.len()-1, 4) }, -22);
        assert_eq!(unsafe { qcom_yoga_rust_check_firmware(image.as_ptr(), image.len(), 3) }, -22);
    }
    #[test]
    fn firmware_abi_rejects_invalid_scalar_inputs_without_deref() {
        let image = [0u8];
        // SAFETY: these invalid inputs must return before accessing any memory.
        assert_eq!(unsafe { qcom_yoga_rust_check_firmware(core::ptr::null(), 1, 4) }, -22);
        assert_eq!(unsafe { qcom_yoga_rust_check_firmware(image.as_ptr(), 0, 4) }, -22);
        assert_eq!(unsafe { qcom_yoga_rust_check_firmware(image.as_ptr(), usize::MAX, 4) }, -22);
    }
    #[test]
    fn ring_geometry_accepts_exact_boundary() {
        assert_eq!(qcom_yoga_rust_ring_size(80, 32, 4, 8, 16, 1, 48), 48);
    }
    #[test]
    fn ring_geometry_rejects_underflow_and_misalignment() {
        for (ram, off) in [(47, 0), (32, 64), (100, 1), (79, 32)] {
            assert_eq!(qcom_yoga_rust_ring_size(ram, off, 4, 8, 16, 1, 48), 0);
        }
    }
    #[test]
    fn ring_geometry_rejects_zero_short_and_overflow() {
        assert_eq!(qcom_yoga_rust_ring_size(4096, 0, 0, 8, 16, 1, 4096), 0);
        assert_eq!(qcom_yoga_rust_ring_size(4096, 0, 4, 0, 16, 1, 4096), 0);
        assert_eq!(qcom_yoga_rust_ring_size(4096, 0, 4, 8, 16, 1, 47), 0);
        assert_eq!(qcom_yoga_rust_ring_size(usize::MAX, 0, u16::MAX, u16::MAX,
                                           u32::MAX, 1, u32::MAX), 0);
    }
    #[test]
    fn cursor_checks_both_indices_and_wrap() {
        assert_eq!(qcom_yoga_rust_ring_pending(8, 2, 5), 3);
        assert_eq!(qcom_yoga_rust_ring_pending(8, 7, 2), 3);
        assert_eq!(qcom_yoga_rust_ring_pending(8, 7, 7), 0);
        assert_eq!(qcom_yoga_rust_ring_pending(8, 7, 8), -22);
        assert_eq!(qcom_yoga_rust_ring_pending(8, 8, 0), -22);
        assert_eq!(qcom_yoga_rust_ring_pending(0, 0, 0), -22);
    }
}
