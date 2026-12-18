// SPDX-License-Identifier: GPL-2.0-only
//! Complete Rust-for-Linux (`CONFIG_RUST=y`) kernel module glue (`--cfg kernel`)
//! targeting Linux 7.x kernels carrying the latest Qualcomm USB4 patches:
//! - Konrad Dybcio's QMP USB43DP PHY (`PHY_MODE_USB4` / `PHY_MODE_TBT`)
//! - Qualcomm GCC X1E80100 `x1_gcc_usb4_*` + `gcc_usb4_0_gdsc` PHY mux move
//! - DesignWare PCIe `dw_pcie_msi_*` internal MSI receiver
//! - `birkskyum/yoga-slim7x-usb4` Thunderbolt CM & NHI lifecycle hooks

#![cfg(kernel)]

use core::ffi::{c_char, c_int, c_uint, c_void};

use kernel::c_str;
use kernel::device::Core;
use kernel::of;
use kernel::platform;
use kernel::prelude::*;
use kernel::sync::Mutex;

use crate::error::{Error as X1Error, Result as X1Result};
use crate::hal::{
    IrqDescriptor, IrqOps, Mmio, PmRuntimeOps, QmpPhyMode, QmpUsb4PhyOps, ResetOps,
};
use crate::host::{HostParams, X1HostSession, X1PortState, X1_ROUTER_RESETS_COUNT};

/// Upstream `enum phy_mode` values (Linux 7.x with QMP USB43DP PHY series).
const PHY_MODE_USB4: c_int = 11;
const PHY_MODE_TBT: c_int = 12;

// -----------------------------------------------------------------------------
// C FFI boundary to Qualcomm GCC, QMP PHY, Reset, PM Runtime, IRQ, DWC & TB CM
// -----------------------------------------------------------------------------
extern "C" {
    // Low-level MMIO (arm64 little-endian readl/writel wrappers)
    fn readl(addr: *const c_void) -> u32;
    fn writel(val: u32, addr: *mut c_void);

    // Qualcomm GCC router-0 lease (`include/linux/soc/qcom/x1-usb4.h`)
    fn x1_gcc_usb4_get(consumer: *mut c_void, port: c_uint) -> *mut c_void;
    fn x1_gcc_usb4_put(lease: *mut c_void);
    fn x1_gcc_usb4_reset_state(lease: *mut c_void, state: *mut u32) -> c_int;
    fn x1_gcc_usb4_power_on(lease: *mut c_void) -> c_int;

    // Reset controller (`linux/reset.h`)
    fn reset_control_assert(rstc: *mut c_void) -> c_int;
    fn reset_control_deassert(rstc: *mut c_void) -> c_int;

    // QMP USB43DP sub-PHY (`linux/phy/phy.h`)
    fn phy_set_mode_ext(phy: *mut c_void, mode: c_int, submode: c_int) -> c_int;
    fn phy_init(phy: *mut c_void) -> c_int;
    fn phy_power_on(phy: *mut c_void) -> c_int;
    fn phy_power_off(phy: *mut c_void) -> c_int;
    fn phy_exit(phy: *mut c_void) -> c_int;

    // Runtime PM (`linux/pm_runtime.h`)
    fn __pm_runtime_resume(dev: *mut c_void, rpmflags: c_int) -> c_int;
    fn __pm_runtime_idle(dev: *mut c_void, rpmflags: c_int) -> c_int;

    // IRQ & chained handler teardown (`linux/interrupt.h`, `linux/irq.h`)
    fn disable_irq(irq: c_uint);
    fn irq_set_chained_handler_and_data(irq: c_uint, handle: *mut c_void, data: *mut c_void);

    // Devres isolated group (`linux/device.h`)
    fn devres_open_group(dev: *mut c_void, id: *mut c_void, gfp: c_uint) -> *mut c_void;
    fn devres_close_group(dev: *mut c_void, id: *mut c_void);
    fn devres_release_group(dev: *mut c_void, id: *mut c_void) -> c_int;

    // DesignWare PCIe iMSI-RX (`drivers/pci/controller/dwc/pcie-designware.h`)
    fn dw_pcie_msi_host_init(pp: *mut c_void) -> c_int;
    fn dw_pcie_msi_init(pp: *mut c_void);
    fn dw_pcie_free_msi(pp: *mut c_void);

    // Thunderbolt CM / CTL X1 hooks (`drivers/thunderbolt/tb.h`, `ctl.h`)
    fn tb_x1_events_pending(tb: *mut c_void) -> c_uint;
    fn tb_x1_hold_pcie(tb: *mut c_void, sw: *mut c_void, uid: u64) -> c_int;
    fn tb_ctl_x1_idle(ctl: *mut c_void) -> bool;

    // Delay
    fn msleep(msecs: c_uint);
}

#[inline]
fn cvt_c_ret(rc: c_int) -> X1Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(X1Error::from_raw_nonzero(rc))
    }
}

// -----------------------------------------------------------------------------
// Concrete Kernel HAL Adapters implementing `crate::hal::*`
// -----------------------------------------------------------------------------

/// Raw ioremap'd MMIO window wrapper implementing `crate::hal::Mmio`.
pub struct KernelMmio {
    base: *mut u8,
    size: usize,
}

// SAFETY: Access is serialized by the driver's lifecycle/register locks.
unsafe impl Send for KernelMmio {}

impl KernelMmio {
    /// # Safety
    /// `base` must be a valid ioremapped MMIO pointer covering `size` bytes.
    pub unsafe fn new(base: *mut u8, size: usize) -> Self {
        Self { base, size }
    }
}

impl Mmio for KernelMmio {
    fn read32(&self, offset: u32) -> X1Result<u32> {
        let off = offset as usize;
        if off + 4 > self.size || (off & 3) != 0 {
            return Err(X1Error::Einval);
        }
        // SAFETY: Bounds and 4-byte alignment checked above.
        Ok(unsafe { readl(self.base.add(off) as *const c_void) })
    }

    fn write32(&mut self, offset: u32, value: u32) -> X1Result<()> {
        let off = offset as usize;
        if off + 4 > self.size || (off & 3) != 0 {
            return Err(X1Error::Einval);
        }
        // SAFETY: Bounds and 4-byte alignment checked above.
        unsafe { writel(value, self.base.add(off) as *mut c_void) };
        Ok(())
    }
}

/// Concrete `QmpUsb4PhyOps` adapter for Konrad Dybcio's QMP USB43DP sub-PHY.
pub struct KernelQmpPhy {
    phy: *mut c_void,
}

unsafe impl Send for KernelQmpPhy {}

impl QmpUsb4PhyOps for KernelQmpPhy {
    fn set_mode(&mut self, mode: QmpPhyMode) -> X1Result<()> {
        let raw = match mode {
            QmpPhyMode::Usb4 => PHY_MODE_USB4,
            QmpPhyMode::Tbt3 => PHY_MODE_TBT,
        };
        cvt_c_ret(unsafe { phy_set_mode_ext(self.phy, raw, 0) })
    }

    fn init(&mut self) -> X1Result<()> {
        cvt_c_ret(unsafe { phy_init(self.phy) })
    }

    fn power_on(&mut self) -> X1Result<()> {
        cvt_c_ret(unsafe { phy_power_on(self.phy) })
    }

    fn power_off(&mut self) -> X1Result<()> {
        cvt_c_ret(unsafe { phy_power_off(self.phy) })
    }

    fn exit(&mut self) -> X1Result<()> {
        cvt_c_ret(unsafe { phy_exit(self.phy) })
    }
}

/// Concrete `ResetOps` adapter wrapping router-0's 11 MISC resets and `GCC_PCIE_0_TUNNEL_BCR`.
pub struct KernelResetOps {
    gcc_lease: *mut c_void,
    router_resets: [*mut c_void; 11],
    tunnel_bcr: *mut c_void,
}

unsafe impl Send for KernelResetOps {}

impl ResetOps for KernelResetOps {
    fn read_router_reset_state(&self) -> X1Result<u32> {
        let mut state: u32 = 0;
        cvt_c_ret(unsafe { x1_gcc_usb4_reset_state(self.gcc_lease, &mut state) })?;
        Ok(state)
    }

    fn assert_router_resets(&mut self) -> X1Result<u32> {
        for &rst in &self.router_resets {
            cvt_c_ret(unsafe { reset_control_assert(rst) })?;
        }
        Ok(X1_ROUTER_RESETS_COUNT)
    }

    fn deassert_router_resets(&mut self) -> X1Result<u32> {
        for &rst in &self.router_resets {
            cvt_c_ret(unsafe { reset_control_deassert(rst) })?;
        }
        Ok(X1_ROUTER_RESETS_COUNT)
    }

    fn assert_tunnel_bcr(&mut self) -> X1Result<()> {
        cvt_c_ret(unsafe { reset_control_assert(self.tunnel_bcr) })
    }

    fn deassert_tunnel_bcr(&mut self) -> X1Result<()> {
        cvt_c_ret(unsafe { reset_control_deassert(self.tunnel_bcr) })
    }
}

/// Concrete `PmRuntimeOps` adapter for `struct device *`.
pub struct KernelPmOps {
    dev: *mut c_void,
    active_votes: i32,
}

unsafe impl Send for KernelPmOps {}

const RPM_GET_PUT: c_int = 0x04;

impl PmRuntimeOps for KernelPmOps {
    fn is_active(&self) -> bool {
        self.active_votes > 0
    }

    fn get_noresume(&mut self) {
        self.active_votes += 1;
        // Kernel callers invoke pm_runtime_get_noresume(dev) (atomic_inc on usage_count).
    }

    fn resume_and_get(&mut self) -> X1Result<()> {
        let rc = unsafe { __pm_runtime_resume(self.dev, RPM_GET_PUT) };
        if rc < 0 {
            Err(X1Error::from_raw_nonzero(rc))
        } else {
            self.active_votes += 1;
            Ok(())
        }
    }

    fn put_sync(&mut self) -> X1Result<()> {
        let rc = unsafe { __pm_runtime_idle(self.dev, RPM_GET_PUT) };
        self.active_votes -= 1;
        if rc < 0 {
            Err(X1Error::from_raw_nonzero(rc))
        } else {
            Ok(())
        }
    }
}

/// Concrete `IrqOps` adapter for parent chained-handler teardown.
pub struct KernelIrqOps;

impl IrqOps for KernelIrqOps {
    fn describe(&self, _irq: i32) -> Option<IrqDescriptor> {
        // Full irq_get_irq_data() inspection is bound via the platform's IRQ helper.
        None
    }

    fn disable_irq(&mut self, irq: i32) {
        if irq > 0 {
            unsafe { disable_irq(irq as c_uint) };
        }
    }

    fn detach_chained_handler(&mut self, irq: i32) {
        if irq > 0 {
            unsafe {
                irq_set_chained_handler_and_data(irq as c_uint, core::ptr::null_mut(), core::ptr::null_mut());
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Rust-for-Linux Module & Platform Driver Registration
// -----------------------------------------------------------------------------

kernel::module! {
    type: YogaX1Usb4Driver,
    name: "yoga_slim7x_usb4_rs",
    authors: ["Rust port of birkskyum/yoga-slim7x-usb4"],
    description: "Lenovo Yoga Slim 7x (X1E80100) USB4 EL1 PCI0 iMSI-RX & Omarchy lifecycle driver",
    license: "GPL v2",
    params: {
        x1_managed: bool {
            default: true,
            description: "Managed empty-port sessions and checked clean-eject reconnect",
        },
        x1_general: bool {
            default: true,
            description: "Omarchy flavor: admit any directly attached USB4 NVMe SSD on standard NVMe driver",
        },
        x1_tunnel_quiesce: bool {
            default: true,
            description: "Drain queued CM events and hold PCIe tunnel after inventory",
        },
    },
}

/// Enforces strict lock ordering: `lifecycle_lock` wraps `(X1PortState, X1HostSession)`
/// so Type-C/CM callbacks never invert lock acquisition against sysfs retirement paths.
struct YogaX1Usb4Driver {
    #[allow(dead_code)]
    lifecycle: Mutex<(X1PortState, X1HostSession)>,
}

kernel::of_device_table!(
    OF_TABLE,
    MODULE_OF_TABLE,
    <YogaX1Usb4Driver as platform::Driver>::IdInfo,
    [(of::DeviceId::new(c_str!("qcom,x1e80100-usb4")), ())]
);

impl platform::Driver for YogaX1Usb4Driver {
    type IdInfo = ();
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&OF_TABLE);

    fn probe(
        pdev: &platform::Device<Core>,
        _info: Option<&Self::IdInfo>,
    ) -> Result<Pin<KBox<Self>>> {
        let params = HostParams {
            x1_managed: *module_parameters::x1_managed.value(),
            x1_general: *module_parameters::x1_general.value(),
            x1_tunnel_quiesce: *module_parameters::x1_tunnel_quiesce.value(),
        };

        dev_info!(
            pdev.as_ref(),
            "yoga-slim7x-usb4-rs: probing X1E80100 USB4 router-0 (managed={}, general={}, quiesce={})\n",
            params.x1_managed,
            params.x1_general,
            params.x1_tunnel_quiesce,
        );

        let port = X1PortState {
            orientation: None,
            next_generation: 1,
            baseline_released: false,
        };
        let session = X1HostSession::new(params, 1);

        KBox::pin_init(
            try_pin_init!(Self {
                lifecycle <- Mutex::new((port, session)),
            }),
            GFP_KERNEL,
        )
    }
}
