// SPDX-License-Identifier: GPL-2.0-only
//! Kernel-compatible errno definitions for `#![no_std]` driver logic.

/// Linux errno codes used across the X1 USB4 / PCI0 / iMSI-RX driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Error {
    Eperm = -1,
    Enoent = -2,
    Eio = -5,
    Eagain = -11,
    Enomem = -12,
    Ebusy = -16,
    Enodev = -19,
    Einval = -22,
    Erange = -34,
    Eopnotsupp = -95,
    Eshutdown = -108,
    Etimedout = -110,
    Ehostdown = -112,
    Ealready = -114,
}

impl Error {
    /// Returns the negative Linux errno integer value.
    #[inline]
    pub const fn to_errno(self) -> i32 {
        self as i32
    }

    /// Normalizes a raw callback return code: negative values map to their
    /// corresponding errno (or `Eio` if unknown); positive values fail closed
    /// to `Eio` as required by the X1 bring-up guards.
    #[inline]
    pub const fn from_raw_nonzero(code: i32) -> Self {
        match code {
            -1 => Self::Eperm,
            -2 => Self::Enoent,
            -5 => Self::Eio,
            -11 => Self::Eagain,
            -12 => Self::Enomem,
            -16 => Self::Ebusy,
            -19 => Self::Enodev,
            -22 => Self::Einval,
            -34 => Self::Erange,
            -95 => Self::Eopnotsupp,
            -108 => Self::Eshutdown,
            -110 => Self::Etimedout,
            -112 => Self::Ehostdown,
            -114 => Self::Ealready,
            _ => Self::Eio,
        }
    }
}

pub type Result<T = ()> = core::result::Result<T, Error>;
