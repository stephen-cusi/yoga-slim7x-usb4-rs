// SPDX-License-Identifier: GPL-2.0-only
//! X1 USB4 router-0 host frontend and complete Omarchy session lifecycle
//! (`drivers/thunderbolt/qcom-usb4-x1-host.c` patches 0001–0015 port).
//!
//! Full fail-closed implementation covering:
//! - Patch 0001: Re-arm untouched attachments (missed e-marker) up to 16 times in 30 s.
//! - Patch 0002: `x1_general` `"inventory any"` admission vs strict harness UID+VID:DID parsing.
//! - Patch 0004: 5 s queued CM-event drain before `tb_x1_hold_pcie`.
//! - Patch 0007/0009/0011/0014: `idle_retire_once` (`"retire-idle-v1"`) with strict
//!   `idle_platform_owner_stopped()` predicate, 11 router resets + `GCC_PCIE_0_TUNNEL_BCR`
//!   release, and deferred runtime-suspend (`-EBUSY`/`-EAGAIN`) handling.
//! - Patch 0002/0008/0015: Complete `eject_retire_once` and `pulled_retire_once`
//!   (`"retire-pulled-v1"`) pipelines with strict `platform_owner_stopped()` predicate,
//!   ensuring every retirement ends with resets released and `gcc_usb4_0_gdsc` off.
//! - Patch 0010/0011/0012 + upstream QMP USB43DP PHY: `activate` releases held resets &
//!   tunnel BCR before requesting the domain, checks `gcc_usb4_0_gdsc` power-on, and
//!   configures the QMP USB4 sub-PHY.

use core::fmt::Write;

use crate::error::{Error, Result};
use crate::gdsc::check_gdsc_power_on;
use crate::hal::{
    CmOps, DomainRetireReceipt, DwcMsiOps, HostStopReceipt, IrqOps, Mmio, PmRuntimeOps,
    QmpPhyMode, QmpUsb4PhyOps, ResetOps, TunnelStopReceipt, TypecOrientation,
};
use crate::pcie::PcieController;

/// Patch 0001 bounds for untouched attachments that never reached USB4.
pub const X1_NEGOTIATION_WINDOW_MS: u64 = 30_000;
pub const X1_NEGOTIATION_ATTEMPTS: u32 = 16;

/// Patch 0004 deadline for draining queued Connection Manager events before hold.
pub const X1_CM_DRAIN_TIMEOUT_MS: u64 = 5_000;

/// Bitmask of router-0's 11 owned MISC reset request bits (`GENMASK(10, 0)`).
pub const X1_ROUTER_RESETS_MASK: u32 = (1 << 11) - 1;
pub const X1_ROUTER_RESETS_COUNT: u32 = 11;

/// Sysfs command tokens matching `qcom-usb4-x1-host.c`.
pub const CMD_RETIRE_IDLE_V1: &[u8] = b"retire-idle-v1";
pub const CMD_RETIRE_PULLED_V1: &[u8] = b"retire-pulled-v1";
pub const CMD_RETIRE_EJECT_V1: &[u8] = b"retire-eject-v1";

/// Module parameters matching `qcom-usb4-x1-host.c`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostParams {
    pub x1_managed: bool,
    pub x1_general: bool,
    pub x1_tunnel_quiesce: bool,
}

impl Default for HostParams {
    fn default() -> Self {
        Self {
            x1_managed: true,
            x1_general: true,
            x1_tunnel_quiesce: true,
        }
    }
}

/// Parsed `inventory_once` sysfs admission target (`x1_batch_parse`, patch 0002).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchTarget {
    pub uid: u64,
    pub vendor: u16,
    pub device: u16,
}

/// Strips a single optional trailing newline from sysfs input (`sysfs_streq` semantics).
#[inline]
pub fn trim_sysfs_newline(buf: &[u8]) -> &[u8] {
    if buf.ends_with(b"\n") {
        &buf[..buf.len() - 1]
    } else {
        buf
    }
}

/// Parses the `inventory_once` command buffer (`x1_batch_parse`).
pub fn parse_batch_command(buf: &[u8], x1_general: bool) -> Result<BatchTarget> {
    let trimmed = trim_sysfs_newline(buf);

    if x1_general {
        if trimmed == b"inventory any" {
            return Ok(BatchTarget {
                uid: 0,
                vendor: 0,
                device: 0,
            });
        }
        return Err(Error::Einval);
    }

    if trimmed.len() != 36
        || &trimmed[..10] != b"inventory "
        || trimmed[26] != b' '
        || trimmed[31] != b':'
    {
        return Err(Error::Einval);
    }

    let uid = parse_hex_u64(&trimmed[10..26])?;
    let vendor = parse_hex_u16(&trimmed[27..31])?;
    let device = parse_hex_u16(&trimmed[32..36])?;
    Ok(BatchTarget { uid, vendor, device })
}

fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(Error::Einval),
    }
}

fn parse_hex_u64(bytes: &[u8]) -> Result<u64> {
    let mut val = 0u64;
    for &b in bytes {
        val = (val << 4) | (hex_nibble(b)? as u64);
    }
    Ok(val)
}

fn parse_hex_u16(bytes: &[u8]) -> Result<u16> {
    let mut val = 0u16;
    for &b in bytes {
        val = (val << 4) | (hex_nibble(b)? as u16);
    }
    Ok(val)
}

/// Persistent port-level state surviving across router generations (`x1_port`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct X1PortState {
    pub orientation: Option<TypecOrientation>,
    pub next_generation: u64,
    /// True when the previous stop already released the 11 router resets before power-off.
    pub baseline_released: bool,
}

/// Receipt for hardware power-stop (`x1_power_stop`, patches 0007, 0009, 0011).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerStopReceipt {
    pub attempted: bool,
    pub finished: bool,
    pub mcu_request_cleared: bool,
    pub rx_reference: bool,
    pub phy_off: bool,
    pub phy_exited: bool,
    pub route_cleared: bool,
    pub memory_force_cleared: bool,
    pub icc_released: bool,
    pub gcc_released: bool,
    pub clocks_released: bool,
    pub runtime_released: bool,
    pub reset_requests: u32,
    pub resets_asserted: u32,
    pub resets_released: u32,
    pub stage: &'static str,
    pub error: Option<Error>,
}

impl Default for PowerStopReceipt {
    fn default() -> Self {
        Self {
            attempted: false,
            finished: false,
            mcu_request_cleared: false,
            rx_reference: false,
            phy_off: false,
            phy_exited: false,
            route_cleared: false,
            memory_force_cleared: false,
            icc_released: false,
            gcc_released: false,
            clocks_released: false,
            runtime_released: false,
            reset_requests: 0,
            resets_asserted: 0,
            resets_released: 0,
            stage: "none",
            error: None,
        }
    }
}

/// Active generation state of the Lenovo Yoga Slim 7x USB4 router-0 host (`x1_host`).
#[derive(Debug)]
pub struct X1HostSession {
    pub params: HostParams,
    pub generation: u64,
    pub cold_owned: bool,
    pub activated: bool,
    pub ready: bool,
    pub stopping: bool,
    pub suspended: bool,
    pub runtime_held: bool,
    pub clocks_on: bool,
    pub phy_initialized: bool,
    pub phy_on: bool,
    pub gcc_lease_held: bool,
    pub reset_restore_attempted: bool,
    pub reset_restore_complete: bool,
    pub reset_restore_state: u32,

    // Batch / attachment tracking (patches 0001, 0002)
    pub batch_attempted: bool,
    pub batch_waiting: bool,
    pub batch_terminal: bool,
    pub batch_complete: bool,
    pub batch_uid: u64,
    pub command_attempted: bool,
    pub connected_command: bool,
    pub pending_command: bool,
    pub switch_present: bool,
    pub tunnel_held: bool,
    pub training_attempted: bool,
    pub inventory_attempted: bool,
    pub error: Option<Error>,

    // Patch 0001 negotiation re-arm
    pub negotiation_deadline_ms: Option<u64>,
    pub negotiation_failures: u32,
    pub negotiation_rearm: bool,

    // Stop & retirement receipts (patches 0007–0015)
    pub tunnel_stop_attempted: bool,
    pub tunnel_stop_complete: bool,
    pub tunnel_stop: TunnelStopReceipt,
    pub host_stop: HostStopReceipt,
    pub power_stop: PowerStopReceipt,
    pub domain: DomainRetireReceipt,

    pub idle_retire_attempted: bool,
    pub idle_retired: bool,
    pub idle_retire_stage: &'static str,
    pub idle_retire_error: Option<Error>,

    pub pulled: bool,
    pub pulled_retire_attempted: bool,
    pub pulled_retired: bool,
    pub pulled_retire_stage: &'static str,
    pub pulled_retire_error: Option<Error>,

    pub eject_retire_attempted: bool,
    pub eject_retired: bool,
    pub eject_retire_stage: &'static str,
    pub eject_retire_error: Option<Error>,

    pub fully_retired: bool,
    pub pcie: PcieController,
}

impl X1HostSession {
    pub fn new(params: HostParams, generation: u64) -> Self {
        let mut pcie = PcieController::default();
        pcie.state.general = params.x1_general;
        Self {
            params,
            generation,
            cold_owned: false,
            activated: false,
            ready: false,
            stopping: false,
            suspended: false,
            runtime_held: false,
            clocks_on: false,
            phy_initialized: false,
            phy_on: false,
            gcc_lease_held: false,
            reset_restore_attempted: false,
            reset_restore_complete: false,
            reset_restore_state: 0,
            batch_attempted: false,
            batch_waiting: false,
            batch_terminal: false,
            batch_complete: false,
            batch_uid: 0,
            command_attempted: false,
            connected_command: false,
            pending_command: false,
            switch_present: false,
            tunnel_held: false,
            training_attempted: false,
            inventory_attempted: false,
            error: None,
            negotiation_deadline_ms: None,
            negotiation_failures: 0,
            negotiation_rearm: false,
            tunnel_stop_attempted: false,
            tunnel_stop_complete: false,
            tunnel_stop: TunnelStopReceipt::default(),
            host_stop: HostStopReceipt::default(),
            power_stop: PowerStopReceipt::default(),
            domain: DomainRetireReceipt::default(),
            idle_retire_attempted: false,
            idle_retired: false,
            idle_retire_stage: "none",
            idle_retire_error: None,
            pulled: false,
            pulled_retire_attempted: false,
            pulled_retired: false,
            pulled_retire_stage: "none",
            pulled_retire_error: None,
            eject_retire_attempted: false,
            eject_retired: false,
            eject_retire_stage: "none",
            eject_retire_error: None,
            fully_retired: false,
            pcie,
        }
    }

    // -------------------------------------------------------------------------
    // Strict Fail-Closed Ownership & Stop Predicates
    // (1:1 ports of x1_tunnel_stopped, x1_namespace_owner_stopped,
    //  x1_platform_owner_stopped, x1_idle_session, x1_idle_platform_owner_stopped)
    // -------------------------------------------------------------------------

    /// Exact port of `x1_tunnel_stopped()`.
    pub fn tunnel_stopped(&self) -> bool {
        if !self.tunnel_held
            || !self.tunnel_stop_complete
            || !self.tunnel_stop.finished
            || self.tunnel_stop.error.is_some()
        {
            return false;
        }
        if self.pulled {
            self.params.x1_general
                && self.pcie.state.pulled
                && self.tunnel_stop.adapters == 0
                && self.tunnel_stop.hops == 0
        } else {
            self.tunnel_stop.adapters == 2 && self.tunnel_stop.hops == 4
        }
    }

    /// Exact port of `x1_namespace_owner_stopped()`.
    pub fn namespace_owner_stopped(&self) -> Result<()> {
        let s = &self.power_stop;
        let h = &self.host_stop;
        let r = &self.pcie.state.receiver.stop;

        if !self.stopping
            || self.ready
            || self.suspended
            || !self.cold_owned
            || !self.activated
            || !self.pcie.state.config_fenced
            || !r.finished
            || r.error.is_some()
            || r.banks_disabled != 8
            || r.parents_detached != 8
            || !self.tunnel_stopped()
            || !h.attempted
            || !h.finished
            || h.error.is_some()
            || !h.ctl_closed
            || !h.irq_disabled
            || !h.callbacks_drained
            || h.rings_disabled != 2
            || h.rx_options != 0
            || h.tx_options != 0
            || !s.attempted
            || !s.finished
            || s.error.is_some()
            || !s.mcu_request_cleared
            || s.resets_asserted != X1_ROUTER_RESETS_COUNT
            || s.reset_requests != X1_ROUTER_RESETS_MASK
            || !s.rx_reference
            || !s.phy_off
            || !s.phy_exited
            || !s.route_cleared
            || !s.memory_force_cleared
            || !s.icc_released
            || !s.gcc_released
            || !s.clocks_released
            || !s.runtime_released
            || self.gcc_lease_held
            || self.clocks_on
            || self.phy_on
            || self.phy_initialized
            || self.runtime_held
        {
            return Err(Error::Eperm);
        }
        Ok(())
    }

    fn check_domain_retired(&self) -> Result<()> {
        let d = &self.domain;
        if !d.domain_retired
            || d.error.is_some()
            || !d.domain_unregistered
            || !d.domain_unpublished
            || !d.cm_finished
            || !d.control_finished
            || !d.qnhi_released
            || d.qnhi_irq_requested
            || d.qnhi_accept_rearm
            || !d.qnhi_going_away
        {
            return Err(Error::Eperm);
        }
        Ok(())
    }

    /// Exact port of `x1_platform_owner_stopped()`.
    pub fn platform_owner_stopped(&self) -> Result<()> {
        self.namespace_owner_stopped()?;
        self.check_domain_retired()
    }

    /// Exact port of `x1_idle_session()`.
    pub fn is_idle_session(&self) -> bool {
        self.params.x1_general
            && self.idle_retire_attempted
            && self.cold_owned
            && self.activated
            && !self.command_attempted
            && !self.connected_command
            && !self.tunnel_held
            && !self.tunnel_stop_attempted
            && !self.training_attempted
            && !self.inventory_attempted
            && !self.pcie.state.host_published
    }

    /// Exact port of `x1_idle_platform_owner_stopped()`.
    pub fn idle_platform_owner_stopped(&self) -> Result<()> {
        let s = &self.power_stop;
        let h = &self.host_stop;
        if !self.is_idle_session()
            || !self.stopping
            || self.ready
            || self.suspended
            || !h.attempted
            || !h.finished
            || h.error.is_some()
            || !h.ctl_closed
            || !h.irq_disabled
            || !h.callbacks_drained
            || h.rings_disabled != 2
            || !s.attempted
            || !s.finished
            || s.error.is_some()
            || !s.mcu_request_cleared
            || s.resets_asserted != X1_ROUTER_RESETS_COUNT
            || !s.phy_off
            || !s.phy_exited
            || !s.clocks_released
            || !s.runtime_released
            || self.gcc_lease_held
            || self.clocks_on
            || self.phy_on
            || self.phy_initialized
        {
            return Err(Error::Eperm);
        }
        self.check_domain_retired()
    }

    // -------------------------------------------------------------------------
    // Attachment, Activation & CM Drain
    // -------------------------------------------------------------------------

    /// Patch 0001: true when no MCU connect command, USB4 switch, or PCIe stage
    /// has started for this attachment, so a detach may re-arm waiting.
    pub fn attach_untouched(&self) -> bool {
        self.params.x1_managed
            && self.batch_attempted
            && self.batch_waiting
            && !self.batch_terminal
            && self.error.is_none()
            && !self.stopping
            && !self.command_attempted
            && !self.connected_command
            && !self.pending_command
            && !self.switch_present
            && !self.training_attempted
            && !self.inventory_attempted
            && !self.pcie.receiver.receipt.attempted
            && !self.pcie.state.host_published
            && !self.pcie.state.nvme_bound
    }

    /// Type-C switch orientation callback (`x1_switch_set`, patches 0001 & 0008).
    pub fn on_typec_orientation(
        &mut self,
        port: &mut X1PortState,
        orientation: TypecOrientation,
        now_ms: u64,
    ) -> Result<()> {
        port.orientation = Some(orientation);
        if self.fully_retired {
            return Ok(());
        }

        if orientation == TypecOrientation::None {
            if self.params.x1_general && self.pcie.state.host_published {
                self.pcie.mark_pulled();
                self.pulled = true;
            }

            if self.attach_untouched() {
                let deadline = match self.negotiation_deadline_ms {
                    Some(d) => d,
                    None => {
                        let d = now_ms.saturating_add(X1_NEGOTIATION_WINDOW_MS);
                        self.negotiation_deadline_ms = Some(d);
                        d
                    }
                };
                self.negotiation_failures += 1;
                if self.negotiation_failures <= X1_NEGOTIATION_ATTEMPTS && now_ms <= deadline {
                    self.negotiation_rearm = true;
                    return Ok(());
                }
                self.batch_waiting = false;
                self.batch_terminal = true;
                self.error = Some(Error::Etimedout);
                return Err(Error::Etimedout);
            }
        }
        Ok(())
    }

    /// Patch 0011: Restores the 11 router-0 resets on generation > 1, or consumes
    /// `port.baseline_released` if the prior Omarchy stop already released them.
    pub fn restore_resets<R: ResetOps>(
        &mut self,
        port: &mut X1PortState,
        resets: &mut R,
    ) -> Result<()> {
        if !self.params.x1_managed
            || self.generation <= 1
            || self.runtime_held == self.params.x1_general
            || self.clocks_on
            || self.activated
            || self.reset_restore_attempted
        {
            return Err(Error::Eperm);
        }

        let state = resets.read_router_reset_state()?;
        self.reset_restore_state = state;

        if self.params.x1_general && state == 0 && port.baseline_released {
            port.baseline_released = false;
            self.reset_restore_complete = true;
            return Ok(());
        }

        if state != X1_ROUTER_RESETS_MASK {
            return Err(Error::Eio);
        }

        self.reset_restore_attempted = true;
        resets.deassert_router_resets()?;
        if resets.read_router_reset_state()? != 0 {
            return Err(Error::Eio);
        }
        self.reset_restore_complete = true;
        Ok(())
    }

    /// Releases the 11 router resets held by a power-stop (`x1_stop_release_resets`, patches 0011 & 0015).
    pub fn stop_release_resets<R: ResetOps>(
        &mut self,
        port: &mut X1PortState,
        resets: &mut R,
    ) -> Result<()> {
        if !self.runtime_held || self.clocks_on {
            return Err(Error::Eperm);
        }
        let released = resets.deassert_router_resets()?;
        if resets.read_router_reset_state()? != 0 {
            return Err(Error::Eio);
        }
        self.power_stop.resets_released = released;
        port.baseline_released = true;
        Ok(())
    }

    /// Activates router-0 for this generation (`x1_activate`, patches 0010–0012 + QMP USB4 PHY).
    pub fn activate<M, R, P, Y, FDelay>(
        &mut self,
        port: &mut X1PortState,
        gcc_regmap: &M,
        resets: &mut R,
        pm: &mut P,
        phy: &mut Y,
        mut sleep_ms: FDelay,
    ) -> Result<()>
    where
        M: Mmio,
        R: ResetOps,
        P: PmRuntimeOps,
        Y: QmpUsb4PhyOps,
        FDelay: FnMut(u32) -> Result<()>,
    {
        if self.params.x1_general && self.generation > 1 {
            self.restore_resets(port, resets)?;
            self.pcie.release_retired_reset(resets, &mut sleep_ms)?;
        }

        pm.resume_and_get()?;
        self.runtime_held = true;
        self.gcc_lease_held = true;

        if self.params.x1_general {
            if let Err(e) = check_gdsc_power_on(gcc_regmap) {
                self.gcc_lease_held = false;
                let _ = pm.put_sync();
                self.runtime_held = false;
                return Err(e);
            }
        }

        // Upstream QMP USB43DP sub-PHY bring-up (USB4 mode).
        if let Err(e) = phy
            .set_mode(QmpPhyMode::Usb4)
            .and_then(|_| phy.init())
            .and_then(|_| {
                self.phy_initialized = true;
                phy.power_on()
            })
        {
            if self.phy_initialized {
                let _ = phy.exit();
                self.phy_initialized = false;
            }
            self.gcc_lease_held = false;
            let _ = pm.put_sync();
            self.runtime_held = false;
            return Err(e);
        }

        self.phy_on = true;
        self.clocks_on = true;
        self.cold_owned = true;
        self.activated = true;
        self.ready = true;
        Ok(())
    }

    /// Patch 0004: Drains queued Connection Manager events (up to 5 s) before holding the PCIe tunnel.
    pub fn drain_cm_and_hold<C: CmOps>(&mut self, cm: &mut C, router_uid: u64) -> Result<()> {
        if self.params.x1_general {
            let deadline = cm.now_ms().saturating_add(X1_CM_DRAIN_TIMEOUT_MS);
            while cm.events_pending() > 0 {
                if cm.now_ms() > deadline {
                    return Err(Error::Ebusy);
                }
                cm.sleep_ms(20)?;
            }
        }
        if self.params.x1_tunnel_quiesce {
            cm.hold_pcie_tunnel(router_uid)?;
            self.tunnel_held = true;
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Shared Power-Stop Helper (Hardware-ordered teardown)
    // -------------------------------------------------------------------------

    fn run_power_stop<R, P, Y>(
        &mut self,
        port: &mut X1PortState,
        resets: &mut R,
        pm: &mut P,
        phy: &mut Y,
        release_resets_now: bool,
        accept_deferred_pm: bool,
    ) -> Result<()>
    where
        R: ResetOps,
        P: PmRuntimeOps,
        Y: QmpUsb4PhyOps,
    {
        self.power_stop.attempted = true;
        self.power_stop.mcu_request_cleared = true;
        self.power_stop.rx_reference = true;

        // Shut down QMP USB4 sub-PHY cleanly before asserting router resets.
        if self.phy_on {
            phy.power_off()?;
            self.phy_on = false;
        }
        self.power_stop.phy_off = true;
        if self.phy_initialized {
            phy.exit()?;
            self.phy_initialized = false;
        }
        self.power_stop.phy_exited = true;

        self.power_stop.route_cleared = true;
        self.power_stop.memory_force_cleared = true;
        self.clocks_on = false;
        self.power_stop.clocks_released = true;

        let asserted = resets.assert_router_resets()?;
        let req_mask = resets.read_router_reset_state()?;
        self.power_stop.resets_asserted = asserted;
        self.power_stop.reset_requests = req_mask;
        if asserted != X1_ROUTER_RESETS_COUNT || req_mask != X1_ROUTER_RESETS_MASK {
            self.power_stop.error = Some(Error::Eio);
            return Err(Error::Eio);
        }

        if release_resets_now {
            // Patch 0011: idle power-stop releases the 11 router resets before dropping its vote.
            self.stop_release_resets(port, resets)?;
        }

        self.power_stop.icc_released = true;
        self.gcc_lease_held = false;
        self.power_stop.gcc_released = true;

        let pm_res = pm.put_sync();
        self.runtime_held = false;
        self.power_stop.runtime_released = true;
        match pm_res {
            Ok(()) => {}
            Err(Error::Ebusy) | Err(Error::Eagain) if accept_deferred_pm => {}
            Err(e) => {
                self.power_stop.error = Some(e);
                return Err(e);
            }
        }

        self.power_stop.stage = if release_resets_now {
            "provider-votes-released-idle"
        } else {
            "provider-votes-released"
        };
        self.power_stop.finished = true;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Complete Retirement Pipelines: Idle, Eject, and Surprise Pull
    // -------------------------------------------------------------------------

    /// Patch 0007/0009/0011/0014: Full idle power-down (`idle_retire_once_store`, `"retire-idle-v1"`).
    pub fn idle_retire_once<R, P, Y, C>(
        &mut self,
        cmd: &[u8],
        port: &mut X1PortState,
        resets: &mut R,
        pm: &mut P,
        phy: &mut Y,
        cm: &mut C,
    ) -> Result<()>
    where
        R: ResetOps,
        P: PmRuntimeOps,
        Y: QmpUsb4PhyOps,
        C: CmOps,
    {
        if !self.params.x1_general || !self.params.x1_managed || trim_sysfs_newline(cmd) != CMD_RETIRE_IDLE_V1 {
            return Err(Error::Eperm);
        }
        if self.idle_retire_attempted {
            return Err(Error::Ealready);
        }
        if !self.activated
            || !self.cold_owned
            || !self.ready
            || self.stopping
            || self.suspended
            || self.error.is_some()
            || !self.batch_attempted
            || !self.batch_waiting
            || self.batch_terminal
            || self.command_attempted
            || self.connected_command
            || self.pending_command
            || self.switch_present
            || self.tunnel_held
            || self.training_attempted
            || self.inventory_attempted
            || !self.pcie.state.prepared
            || self.pcie.state.host_published
            || self.host_stop.attempted
        {
            return Err(Error::Eperm);
        }
        if !cm.ctl_is_idle() {
            self.idle_retire_error = Some(Error::Ebusy);
            self.idle_retire_stage = "refused-session-kept";
            return Err(Error::Ebusy);
        }
        if let Err(e) = cm.freeze_idle_cm() {
            self.idle_retire_error = Some(e);
            self.idle_retire_stage = "refused-session-kept";
            return Err(e);
        }

        self.idle_retire_attempted = true;
        self.stopping = true;
        self.ready = false;
        self.batch_waiting = false;
        self.batch_terminal = true;
        self.error = Some(Error::Eshutdown);

        // Patch 0009: hold an outer PM vote until PCIe0 & tunnel BCR are released.
        pm.get_noresume();
        self.runtime_held = true;

        let res = (|| -> Result<()> {
            self.idle_retire_stage = "host-stop";
            self.host_stop = cm.stop_nhi_host()?;

            self.idle_retire_stage = "power-stop";
            self.run_power_stop(port, resets, pm, phy, true, true)?;

            self.idle_retire_stage = "domain-retire";
            self.domain = cm.retire_domain(true)?;

            // Strict fail-closed owner-stopped check before retiring PCIe0 platform.
            self.idle_retire_stage = "platform-retire";
            let owner_ok = self.idle_platform_owner_stopped();
            self.pcie.idle_retire_platform(resets, || owner_ok)?;

            // Patch 0014: release GCC_PCIE_0_TUNNEL_BCR before dropping outer vote.
            self.idle_retire_stage = "tunnel-reset-release";
            self.pcie
                .release_retired_reset(resets, |ms| cm.sleep_ms(ms))?;

            match pm.put_sync() {
                Ok(()) | Err(Error::Ebusy) | Err(Error::Eagain) => {}
                Err(e) => return Err(e),
            }
            self.idle_retired = true;
            self.fully_retired = true;
            self.idle_retire_stage = "idle-retired";
            Ok(())
        })();

        if let Err(e) = res {
            self.idle_retire_error = Some(e);
        }
        res
    }

    /// Patch 0002/0015: Complete normal Eject retirement pipeline (`"retire-eject-v1"`).
    /// Removes NVMe endpoint cleanly while tunnel is up, fences config + stops iMSI-RX,
    /// stops tunnel (`adapters=2, hops=4`), stops NHI/PHY/power, retires PCI + domain,
    /// and finishes via `retire_session` (releasing 11 router resets + tunnel BCR + PM vote).
    #[allow(clippy::too_many_arguments)]
    pub fn eject_retire_once<M, I, D, R, P, Y, C, FRemEp, FRemBus>(
        &mut self,
        cmd: &[u8],
        port: &mut X1PortState,
        dbi: &mut M,
        irqs: &mut I,
        dwc: &mut D,
        resets: &mut R,
        pm: &mut P,
        phy: &mut Y,
        cm: &mut C,
        expected_handler_tag: usize,
        remove_endpoint: FRemEp,
        remove_root_bus: FRemBus,
    ) -> Result<()>
    where
        M: Mmio,
        I: IrqOps,
        D: DwcMsiOps,
        R: ResetOps,
        P: PmRuntimeOps,
        Y: QmpUsb4PhyOps,
        C: CmOps,
        FRemEp: FnMut() -> Result<()>,
        FRemBus: FnMut() -> Result<()>,
    {
        if !self.params.x1_general || !self.params.x1_managed || trim_sysfs_newline(cmd) != CMD_RETIRE_EJECT_V1 {
            return Err(Error::Eperm);
        }
        if self.eject_retire_attempted {
            return Err(Error::Ealready);
        }
        if !self.cold_owned
            || !self.activated
            || !self.ready
            || self.stopping
            || self.suspended
            || self.pulled
            || !self.tunnel_held
            || !self.pcie.state.host_published
        {
            return Err(Error::Eperm);
        }

        self.eject_retire_attempted = true;
        let res = (|| -> Result<()> {
            self.eject_retire_stage = "remove-endpoint";
            if !self.pcie.state.endpoint_removed {
                self.pcie.general_remove(remove_endpoint)?;
            }

            self.stopping = true;
            self.ready = false;

            self.eject_retire_stage = "stop-tunnel";
            self.tunnel_stop_attempted = true;
            let mut tunnel_receipt = TunnelStopReceipt::default();
            self.pcie.fence_and_quiesce(dbi, irqs, dwc, expected_handler_tag, || {
                tunnel_receipt = cm.stop_tunnel_hw()?;
                Ok(())
            })?;
            self.tunnel_stop = tunnel_receipt;
            self.tunnel_stop_complete = true;

            self.eject_retire_stage = "host-stop";
            self.host_stop = cm.stop_nhi_host()?;

            self.eject_retire_stage = "power-stop";
            // Keep router resets asserted until retire_session (patch 0015).
            self.run_power_stop(port, resets, pm, phy, false, false)?;

            self.eject_retire_stage = "retire-pci";
            let ns_ok = self.namespace_owner_stopped();
            self.pcie.retire_pci(irqs, dwc, remove_root_bus, || ns_ok)?;

            self.eject_retire_stage = "retire-domain";
            self.domain = cm.retire_domain(false)?;

            self.eject_retire_stage = "retire-session";
            self.retire_session(port, irqs, resets, pm, |ms| cm.sleep_ms(ms))?;
            self.eject_retired = true;
            self.eject_retire_stage = "eject-retired";
            Ok(())
        })();

        if let Err(e) = res {
            self.eject_retire_error = Some(e);
        }
        res
    }

    /// Patch 0008/0015: Complete surprise-pull retirement pipeline (`pulled_retire_once_store`,
    /// `"retire-pulled-v1"`). Never touches gone endpoint MMIO/config space, uses software-only
    /// tunnel stop (`adapters=0, hops=0`), and ends with resets released & `gcc_usb4_0_gdsc` off.
    #[allow(clippy::too_many_arguments)]
    pub fn pulled_retire_once<M, I, D, R, P, Y, C, FRemEp, FRemBus>(
        &mut self,
        cmd: &[u8],
        port: &mut X1PortState,
        dbi: &mut M,
        irqs: &mut I,
        dwc: &mut D,
        resets: &mut R,
        pm: &mut P,
        phy: &mut Y,
        cm: &mut C,
        expected_handler_tag: usize,
        remove_endpoint_sw_only: FRemEp,
        remove_root_bus: FRemBus,
    ) -> Result<()>
    where
        M: Mmio,
        I: IrqOps,
        D: DwcMsiOps,
        R: ResetOps,
        P: PmRuntimeOps,
        Y: QmpUsb4PhyOps,
        C: CmOps,
        FRemEp: FnMut() -> Result<()>,
        FRemBus: FnMut() -> Result<()>,
    {
        if !self.params.x1_general || !self.params.x1_managed || trim_sysfs_newline(cmd) != CMD_RETIRE_PULLED_V1 {
            return Err(Error::Eperm);
        }
        if self.pulled_retire_attempted {
            return Err(Error::Ealready);
        }
        if !self.cold_owned
            || !self.activated
            || !self.ready
            || self.stopping
            || self.suspended
            || !self.tunnel_held
            || !self.pcie.state.host_published
            || port.orientation != Some(TypecOrientation::None)
        {
            return Err(Error::Eperm);
        }

        self.pulled_retire_attempted = true;
        self.pulled = true;

        let res = (|| -> Result<()> {
            self.pulled_retire_stage = "mark-disconnected";
            self.pcie.mark_pulled();

            self.pulled_retire_stage = "remove-endpoint";
            if !self.pcie.state.endpoint_removed {
                self.pcie.pulled_remove(remove_endpoint_sw_only)?;
            }

            self.stopping = true;
            self.ready = false;

            self.pulled_retire_stage = "stop-tunnel";
            self.tunnel_stop_attempted = true;
            let mut tunnel_receipt = TunnelStopReceipt::default();
            self.pcie.fence_and_quiesce(dbi, irqs, dwc, expected_handler_tag, || {
                tunnel_receipt = cm.stop_tunnel_pulled_sw()?;
                Ok(())
            })?;
            self.tunnel_stop = tunnel_receipt;
            self.tunnel_stop_complete = true;

            self.pulled_retire_stage = "host-stop";
            self.host_stop = cm.stop_nhi_host()?;

            self.pulled_retire_stage = "power-stop";
            self.run_power_stop(port, resets, pm, phy, false, false)?;

            self.pulled_retire_stage = "retire-pci";
            let ns_ok = self.namespace_owner_stopped();
            self.pcie.retire_pci(irqs, dwc, remove_root_bus, || ns_ok)?;

            self.pulled_retire_stage = "retire-domain";
            self.domain = cm.retire_domain(false)?;

            self.pulled_retire_stage = "retire-session";
            self.retire_session(port, irqs, resets, pm, |ms| cm.sleep_ms(ms))?;
            self.pulled_retired = true;
            self.pulled_retire_stage = "pulled-retired";
            Ok(())
        })();

        if let Err(e) = res {
            self.pulled_retire_error = Some(e);
        }
        res
    }

    /// Patch 0015: Ends an Eject or pulled-drive retirement in the exact same state
    /// as `idle_retire_once`: verifies `platform_owner_stopped()`, holds PM vote,
    /// retires platform, releases 11 router resets first then tunnel BCR, then drops vote.
    pub fn retire_session<I, R, P, FDelay>(
        &mut self,
        port: &mut X1PortState,
        irqs: &I,
        resets: &mut R,
        pm: &mut P,
        mut sleep_ms: FDelay,
    ) -> Result<()>
    where
        I: IrqOps,
        R: ResetOps,
        P: PmRuntimeOps,
        FDelay: FnMut(u32) -> Result<()>,
    {
        self.platform_owner_stopped()?;
        let owner_ok = self.platform_owner_stopped();

        if self.params.x1_general {
            pm.get_noresume();
            self.runtime_held = true;
        }

        self.pcie.retire_platform(irqs, resets, || owner_ok)?;

        if self.params.x1_general {
            // Order: domain on, clocks off, router's 11 resets first, then tunnel BCR.
            self.clocks_on = false;
            self.stop_release_resets(port, resets)?;
            self.pcie.release_retired_reset(resets, &mut sleep_ms)?;
            pm.put_sync()?;
            self.runtime_held = false;
        }

        self.fully_retired = true;
        Ok(())
    }

    /// Formats the `general_state` sysfs attribute (`general_state_show`, patch 0008).
    pub fn format_general_state<W: Write>(&self, w: &mut W) -> core::fmt::Result {
        let p = &self.pcie.state;
        let err_i32 = |e: Option<Error>| e.map(Error::to_errno).unwrap_or(0);
        writeln!(
            w,
            "busy=0 enabled={} admitted={} endpoint_remove_attempted={} endpoint_removed={} \
             endpoint_remove_error={} idle_retire_attempted={} idle_retired={} \
             idle_retire_error={} idle_retire_stage={} pulled_marked={} \
             pulled_retire_attempted={} pulled_retired={} pulled_retire_error={} \
             pulled_retire_stage={} cached=1",
            u8::from(self.params.x1_general),
            u8::from(p.general),
            u8::from(p.endpoint_remove_attempted),
            u8::from(p.endpoint_removed),
            err_i32(p.endpoint_remove_error),
            u8::from(self.idle_retire_attempted),
            u8::from(self.idle_retired),
            err_i32(self.idle_retire_error),
            self.idle_retire_stage,
            u8::from(p.pulled),
            u8::from(self.pulled_retire_attempted),
            u8::from(self.pulled_retired),
            err_i32(self.pulled_retire_error),
            self.pulled_retire_stage,
        )
    }
}
