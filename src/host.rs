// SPDX-License-Identifier: GPL-2.0-only
//! X1 USB4 router-0 host frontend and Omarchy session lifecycle
//! (`drivers/thunderbolt/qcom-usb4-x1-host.c` patches 0001–0015 port).
//!
//! Implements:
//! - Patch 0001: Re-arm untouched attachments (missed e-marker) up to 16 times in 30 s.
//! - Patch 0002: `x1_general` `"inventory any"` admission vs strict harness UID+VID:DID parsing.
//! - Patch 0004: 5 s queued CM-event drain before `tb_x1_hold_pcie`.
//! - Patch 0007/0009/0011/0014: Idle power-down accepting `-EBUSY`/`-EAGAIN` deferred runtime
//!   suspend, releasing all 11 router resets and `GCC_PCIE_0_TUNNEL_BCR` before `gcc_usb4_0_gdsc`
//!   powers down so system resume never sticks.
//! - Patch 0008/0015: Eject and pulled-drive retirement (`retire_session` + `retired_release`)
//!   ending in the exact same reset-released, domain-off state as idle power-down.
//! - Patch 0010/0011/0012: `activate` releasing held resets & tunnel BCR before requesting the
//!   domain, then verifying `gcc_usb4_0_gdsc` reports powered up before touching router MMIO.

use crate::error::{Error, Result};
use crate::gdsc::check_gdsc_power_on;
use crate::hal::{CmOps, IrqOps, Mmio, PmRuntimeOps, ResetOps, TypecOrientation};
use crate::pcie::PcieController;

/// Patch 0001 bounds for untouched attachments that never reached USB4.
pub const X1_NEGOTIATION_WINDOW_MS: u64 = 30_000;
pub const X1_NEGOTIATION_ATTEMPTS: u32 = 16;

/// Patch 0004 deadline for draining queued Connection Manager events before hold.
pub const X1_CM_DRAIN_TIMEOUT_MS: u64 = 5_000;

/// Bitmask of router-0's 11 owned MISC reset request bits (`GENMASK(10, 0)`).
pub const X1_ROUTER_RESETS_MASK: u32 = (1 << 11) - 1;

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

/// Parses the `inventory_once` command buffer (`x1_batch_parse`).
///
/// - When `x1_general == true` (Omarchy flavor): accepts `"inventory any"` (with optional trailing `\n`),
///   returning zeroed `BatchTarget` so the router UID and endpoint IDs are learned at attach.
/// - When `x1_general == false` (harness mode): requires exact `"inventory <16-hex-uid> <4-hex-vid>:<4-hex-did>"`.
pub fn parse_batch_command(buf: &[u8], x1_general: bool) -> Result<BatchTarget> {
    let trimmed = if buf.ends_with(b"\n") {
        &buf[..buf.len() - 1]
    } else {
        buf
    };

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

    // Strict harness format: "inventory " (10) + 16 hex + " " (1) + 4 hex + ":" (1) + 4 hex = 36 bytes
    if trimmed.len() != 36 || &trimmed[..10] != b"inventory " || trimmed[26] != b' ' || trimmed[31] != b':' {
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
    pub clocks_released: bool,
    pub runtime_released: bool,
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
            clocks_released: false,
            runtime_released: false,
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
    pub activated: bool,
    pub ready: bool,
    pub stopping: bool,
    pub runtime_held: bool,
    pub clocks_on: bool,
    pub reset_restore_attempted: bool,
    pub reset_restore_complete: bool,
    pub reset_restore_state: u32,

    // Batch / attachment tracking (patches 0001, 0002)
    pub batch_attempted: bool,
    pub batch_waiting: bool,
    pub batch_terminal: bool,
    pub batch_uid: u64,
    pub command_attempted: bool,
    pub connected_command: bool,
    pub pending_command: bool,
    pub switch_present: bool,
    pub training_attempted: bool,
    pub inventory_attempted: bool,
    pub error: Option<Error>,

    // Patch 0001 negotiation re-arm
    pub negotiation_deadline_ms: Option<u64>,
    pub negotiation_failures: u32,
    pub negotiation_rearm: bool,

    // Power-stop & retirement receipts (patches 0007–0015)
    pub power_stop: PowerStopReceipt,
    pub idle_retire_attempted: bool,
    pub idle_retired: bool,
    pub idle_retire_stage: &'static str,
    pub idle_retire_error: Option<Error>,

    pub pulled: bool,
    pub pulled_retire_attempted: bool,
    pub pulled_retired: bool,
    pub pulled_retire_stage: &'static str,
    pub pulled_retire_error: Option<Error>,

    pub domain_retired: bool,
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
            activated: false,
            ready: false,
            stopping: false,
            runtime_held: false,
            clocks_on: false,
            reset_restore_attempted: false,
            reset_restore_complete: false,
            reset_restore_state: 0,
            batch_attempted: false,
            batch_waiting: false,
            batch_terminal: false,
            batch_uid: 0,
            command_attempted: false,
            connected_command: false,
            pending_command: false,
            switch_present: false,
            training_attempted: false,
            inventory_attempted: false,
            error: None,
            negotiation_deadline_ms: None,
            negotiation_failures: 0,
            negotiation_rearm: false,
            power_stop: PowerStopReceipt::default(),
            idle_retire_attempted: false,
            idle_retired: false,
            idle_retire_stage: "none",
            idle_retire_error: None,
            pulled: false,
            pulled_retire_attempted: false,
            pulled_retired: false,
            pulled_retire_stage: "none",
            pulled_retire_error: None,
            domain_retired: false,
            fully_retired: false,
            pcie,
        }
    }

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
            // Cache physical state only; never touch retired hardware.
            return Ok(());
        }

        if orientation == TypecOrientation::None {
            // Patch 0008: a pulled drive must not see another config/MMIO access.
            if self.params.x1_general && self.pcie.state.host_published {
                self.pcie.mark_pulled();
                self.pulled = true;
            }

            // Patch 0001: if untouched, re-arm waiting within the 30s / 16-attempt window.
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
        let after = resets.read_router_reset_state()?;
        if after != 0 {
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
        let after = resets.read_router_reset_state()?;
        if after != 0 {
            return Err(Error::Eio);
        }
        self.power_stop.resets_released = released;
        port.baseline_released = true;
        Ok(())
    }

    /// Activates the router for this generation (`x1_activate`, patches 0010, 0011, 0012).
    pub fn activate<M, R, P, FDelay>(
        &mut self,
        port: &mut X1PortState,
        gcc_regmap: &M,
        resets: &mut R,
        pm: &mut P,
        mut sleep_ms: FDelay,
    ) -> Result<()>
    where
        M: Mmio,
        R: ResetOps,
        P: PmRuntimeOps,
        FDelay: FnMut(u32) -> Result<()>,
    {
        if self.params.x1_general && self.generation > 1 {
            // Patch 0011 & 0012: gcc_usb4_0_gdsc must never be asked to power on
            // while router resets or GCC_PCIE_0_TUNNEL_BCR are held.
            self.restore_resets(port, resets)?;
            self.pcie.release_retired_reset(resets, &mut sleep_ms)?;
        }

        pm.resume_and_get()?;
        self.runtime_held = true;

        // Patch 0010: never touch the router unless gcc_usb4_0_gdsc reports powered up.
        if self.params.x1_general {
            if let Err(e) = check_gdsc_power_on(gcc_regmap) {
                let _ = pm.put_sync();
                self.runtime_held = false;
                return Err(e);
            }
        }

        self.clocks_on = true;
        self.activated = true;
        self.ready = true;
        Ok(())
    }

    /// Patch 0004: Drains queued Connection Manager events (up to 5 s) before holding the PCIe tunnel.
    pub fn drain_cm_and_hold<C: CmOps>(&self, cm: &mut C, router_uid: u64) -> Result<()> {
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
        }
        Ok(())
    }

    /// Patch 0007/0009/0011/0014: Powers down an idle prepared router before system sleep.
    /// Keeps a PM runtime vote until PCIe0 is retired and both router resets and
    /// `GCC_PCIE_0_TUNNEL_BCR` are released, then drops the vote (accepting deferred
    /// `-EBUSY`/`-EAGAIN` runtime suspend).
    pub fn idle_retire_once<R, P, C>(
        &mut self,
        port: &mut X1PortState,
        resets: &mut R,
        pm: &mut P,
        cm: &mut C,
    ) -> Result<()>
    where
        R: ResetOps,
        P: PmRuntimeOps,
        C: CmOps,
    {
        if !self.params.x1_general {
            return Err(Error::Eperm);
        }
        if self.idle_retire_attempted {
            return Err(Error::Ealready);
        }
        if !cm.ctl_is_idle() || self.pcie.state.host_published {
            return Err(Error::Ebusy);
        }

        self.idle_retire_attempted = true;
        self.stopping = true;
        self.ready = false;
        self.batch_waiting = false;
        self.batch_terminal = true;
        self.error = Some(Error::Eshutdown);

        // Keep router powered until PCIe0 & resets are cleanly released (patch 0009).
        pm.get_noresume();
        self.runtime_held = true;

        let res = (|| -> Result<()> {
            self.idle_retire_stage = "power-stop";
            self.clocks_on = false;
            self.power_stop.attempted = true;
            self.power_stop.clocks_released = true;
            self.power_stop.resets_asserted = resets.assert_router_resets()?;
            // Patch 0011: release the 11 router resets before the domain goes off.
            self.stop_release_resets(port, resets)?;
            self.power_stop.finished = true;

            // Patch 0009: accept -EBUSY / -EAGAIN deferred runtime suspend.
            match pm.put_sync() {
                Ok(()) | Err(Error::Ebusy) | Err(Error::Eagain) => {
                    self.power_stop.runtime_released = true;
                }
                Err(e) => return Err(e),
            }

            self.idle_retire_stage = "platform-retire";
            self.pcie.idle_retire_platform(resets, || Ok(()))?;

            // Patch 0014: release GCC_PCIE_0_TUNNEL_BCR before the domain goes off so
            // a system resume (which powers gcc_usb4_0_gdsc on in noirq) never sticks.
            self.idle_retire_stage = "tunnel-reset-release";
            self.pcie
                .release_retired_reset(resets, |ms| cm.sleep_ms(ms))?;

            // Drop the outer retirement vote so gcc_usb4_0_gdsc powers off.
            match pm.put_sync() {
                Ok(()) | Err(Error::Ebusy) | Err(Error::Eagain) => {}
                Err(e) => return Err(e),
            }
            self.runtime_held = false;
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

    /// Patch 0015: Ends an Eject or pulled-drive retirement in the exact same state
    /// as `idle_retire_once`: router resets released first, then tunnel BCR released,
    /// then runtime vote dropped so `gcc_usb4_0_gdsc` powers off cleanly.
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
        if self.params.x1_general {
            // Keep the domain on until the stop's resets and tunnel BCR are released.
            pm.get_noresume();
            self.runtime_held = true;
        }

        self.pcie.retire_platform(irqs, resets, || Ok(()))?;

        if self.params.x1_general {
            // Order: domain on, clocks off, router's 11 resets first, then tunnel BCR.
            self.clocks_on = false;
            self.stop_release_resets(port, resets)?;
            self.pcie.release_retired_reset(resets, &mut sleep_ms)?;
            pm.put_sync()?;
            self.runtime_held = false;
        }

        self.domain_retired = true;
        self.fully_retired = true;
        if self.pulled {
            self.pulled_retired = true;
            self.pulled_retire_stage = "pulled-retired";
        }
        Ok(())
    }
}
