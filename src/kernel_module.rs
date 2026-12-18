// SPDX-License-Identifier: GPL-2.0-only
//! Rust-for-Linux (`CONFIG_RUST=y`) kernel module glue (`--cfg kernel`).
//!
//! Targets Linux 6.15+ / 7.x `kernel::platform::Driver` and `kernel::module!`
//! APIs, bridging the `#![no_std]` state machines in `host`, `pcie`, `imsi`,
//! `imsi_policy`, `pci0_mem`, and `gdsc` to the kernel's platform, PCI, IRQ,
//! reset, clock, and runtime-PM subsystems.

#![cfg(kernel)]

use kernel::c_str;
use kernel::device::Core;
use kernel::of;
use kernel::platform;
use kernel::prelude::*;
use kernel::sync::Mutex;

use crate::host::{HostParams, X1HostSession, X1PortState};

// C FFI boundary to Qualcomm GCC lease helpers (`include/linux/soc/qcom/x1-usb4.h`)
// and DesignWare PCIe MSI helpers (`drivers/pci/controller/dwc/pcie-designware.h`).
extern "C" {
    fn x1_gcc_usb4_power_on(lease: *mut core::ffi::c_void) -> core::ffi::c_int;
    fn x1_gcc_usb4_reset_state(lease: *mut core::ffi::c_void, state: *mut u32) -> core::ffi::c_int;
}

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

struct YogaX1Usb4Driver {
    #[allow(dead_code)]
    state: Mutex<(X1PortState, X1HostSession)>,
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
            "yoga-slim7x-usb4-rs: probing X1E80100 USB4 router-0 (managed={}, general={})\n",
            params.x1_managed,
            params.x1_general,
        );

        let port = X1PortState {
            orientation: None,
            next_generation: 1,
            baseline_released: false,
        };
        let session = X1HostSession::new(params, 1);

        KBox::pin_init(
            try_pin_init!(Self {
                state <- Mutex::new((port, session)),
            }),
            GFP_KERNEL,
        )
    }
}
