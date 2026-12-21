// SPDX-License-Identifier: GPL-2.0-only
//! Offline admission policy for the single-router experiment.
//! No register access, device probing or authorization of PCIe/DMA tunnels.
//! The integration must serialize events under one per-port owner, issue actual
//! drain receipts from Linux USB/DP owners and keep a faulted lease reserved.

use crate::error::{Error, Result};
use crate::router::LinkConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase { Available, Draining, Granted, Retiring, Fault }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Peer { Usb, DisplayPort }

/// Confirmed observations from the integration, never inferred from an empty
/// USB tree or simply seeing a USB4 mux mode. Unknown must be false.
#[derive(Debug, Clone, Copy)]
pub struct Admission {
    pub yoga_board_verified: bool,
    pub port: u8,
    pub cable_identity_valid: bool,
    pub mux_usb4_or_tbt: bool,
    pub boot_storage_independent: bool,
    pub iommu_attached: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RetireReceipt {
    pub callbacks_drained: bool,
    pub irq_quiesced: bool,
    pub dma_stopped: bool,
    pub mcu_stopped: bool,
    pub routing_restored: bool,
    pub shared_power_preserved: bool,
}

impl RetireReceipt {
    fn complete(self) -> bool {
        self.callbacks_drained && self.irq_quiesced && self.dma_stopped
            && self.mcu_stopped && self.routing_restored && self.shared_power_preserved
    }
}

/// One instance for the entire Router0 owner lifetime, never reset to clear a
/// fault or recycle a ticket. The receipt API is a model, not a proof of
/// hardware effects; callers must confirm completion with Linux subsystems.
#[derive(Debug)]
pub struct PortGate {
    generation: u64,
    phase: Phase,
    link: Option<LinkConfig>,
    usb_drained: bool,
    dp_drained: bool,
}

impl Default for PortGate {
    fn default() -> Self {
        Self { generation: 0, phase: Phase::Available, link: None,
            usb_drained: false, dp_drained: false }
    }
}

impl PortGate {
    pub fn phase(&self) -> Phase { self.phase }

    pub fn request(&mut self, a: Admission, link: LinkConfig) -> Result<Ticket> {
        if self.phase != Phase::Available { return Err(Error::Ebusy); }
        link.validate()?;
        if a.port != 0 || !a.yoga_board_verified || !a.cable_identity_valid
            || !a.mux_usb4_or_tbt || !a.boot_storage_independent || !a.iommu_attached {
            return Err(Error::Eperm);
        }
        self.generation = self.generation.checked_add(1).ok_or(Error::Erange)?;
        self.link = Some(link);
        self.usb_drained = false;
        self.dp_drained = false;
        self.phase = Phase::Draining;
        Ok(Ticket(self.generation))
    }

    fn current(&self, ticket: Ticket) -> bool {
        self.generation == ticket.0 && self.link.is_some()
    }

    pub fn acknowledge_drain(&mut self, ticket: Ticket, peer: Peer,
                             confirmed: bool) -> Result<()> {
        if !self.current(ticket) || self.phase != Phase::Draining {
            return Err(Error::Eperm);
        }
        if !confirmed {
            self.phase = Phase::Retiring;
            return Err(Error::Ebusy);
        }
        match peer {
            Peer::Usb => self.usb_drained = true,
            Peer::DisplayPort => self.dp_drained = true,
        }
        Ok(())
    }

    /// Recheck the actual attachment before granting exclusive ownership.
    /// A missing/changed snapshot is a retirement event, not a retry.
    pub fn grant(&mut self, ticket: Ticket, actual: Option<LinkConfig>) -> Result<()> {
        if !self.current(ticket) || self.phase != Phase::Draining {
            return Err(Error::Eperm);
        }
        if actual != self.link {
            self.phase = Phase::Retiring;
            return Err(Error::Enodev);
        }
        if !(self.usb_drained && self.dp_drained) { return Err(Error::Ebusy); }
        self.phase = Phase::Granted;
        Ok(())
    }

    /// Also check current cable generation at the integration boundary.
    pub fn may_program(&self, ticket: Ticket, actual: Option<LinkConfig>) -> bool {
        self.phase == Phase::Granted && self.current(ticket) && actual == self.link
    }

    /// Physical detach or cancellation, including during drain.
    pub fn retire(&mut self, ticket: Ticket) -> Result<()> {
        if !self.current(ticket) { return Err(Error::Eperm); }
        match self.phase {
            Phase::Draining | Phase::Granted | Phase::Retiring => {
                self.phase = Phase::Retiring;
                Ok(())
            }
            _ => Err(Error::Eperm),
        }
    }

    /// Never release shared resources if any cleanup step is uncertain.
    pub fn finish(&mut self, ticket: Ticket, receipt: RetireReceipt) -> Result<()> {
        if !self.current(ticket) || self.phase != Phase::Retiring {
            return Err(Error::Eperm);
        }
        if !receipt.complete() {
            self.phase = Phase::Fault;
            return Err(Error::Eio);
        }
        self.link = None;
        self.usb_drained = false;
        self.dp_drained = false;
        self.phase = Phase::Available;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hal::{QmpPhyMode, TypecOrientation};
    fn admission() -> Admission {
        Admission { yoga_board_verified: true, port: 0, cable_identity_valid: true,
            mux_usb4_or_tbt: true, boot_storage_independent: true, iommu_attached: true }
    }
    fn link() -> LinkConfig {
        LinkConfig { mode: QmpPhyMode::Usb4, orientation: TypecOrientation::Normal,
            cable_gen: 3, active_cable: false }
    }
    fn complete() -> RetireReceipt {
        RetireReceipt { callbacks_drained: true, irq_quiesced: true, dma_stopped: true,
            mcu_stopped: true, routing_restored: true, shared_power_preserved: true }
    }
    fn granted(g: &mut PortGate) -> Ticket {
        let t = g.request(admission(), link()).unwrap();
        g.acknowledge_drain(t, Peer::Usb, true).unwrap();
        g.acknowledge_drain(t, Peer::DisplayPort, true).unwrap();
        g.grant(t, Some(link())).unwrap();
        t
    }
    #[test]
    fn denies_all_missing_admission_facts_and_other_ports() {
        for a in [
            Admission { yoga_board_verified: false, ..admission() },
            Admission { port: 1, ..admission() }, Admission { port: 2, ..admission() },
            Admission { cable_identity_valid: false, ..admission() },
            Admission { mux_usb4_or_tbt: false, ..admission() },
            Admission { boot_storage_independent: false, ..admission() },
            Admission { iommu_attached: false, ..admission() },
        ] {
            let mut g = PortGate::default();
            assert_eq!(g.request(a, link()), Err(Error::Eperm));
            assert_eq!(g.phase(), Phase::Available);
        }
    }
    #[test]
    fn requires_both_real_peer_receipts() {
        let mut g = PortGate::default();
        let t = g.request(admission(), link()).unwrap();
        g.acknowledge_drain(t, Peer::Usb, true).unwrap();
        g.acknowledge_drain(t, Peer::Usb, true).unwrap();
        assert_eq!(g.grant(t, Some(link())), Err(Error::Ebusy));
        assert!(!g.may_program(t, Some(link())));
        g.acknowledge_drain(t, Peer::DisplayPort, true).unwrap();
        g.grant(t, Some(link())).unwrap();
        assert!(g.may_program(t, Some(link())));
        assert!(!g.may_program(t, None));
    }
    #[test]
    fn detached_during_drain_cannot_grant() {
        let mut g = PortGate::default();
        let t = g.request(admission(), link()).unwrap();
        assert_eq!(g.grant(t, None), Err(Error::Enodev));
        assert_eq!(g.phase(), Phase::Retiring);
        assert!(g.grant(t, Some(link())).is_err());
        g.finish(t, complete()).unwrap();
    }
    #[test]
    fn failed_drain_requires_retirement() {
        let mut g = PortGate::default();
        let t = g.request(admission(), link()).unwrap();
        assert_eq!(g.acknowledge_drain(t, Peer::DisplayPort, false), Err(Error::Ebusy));
        assert_eq!(g.phase(), Phase::Retiring);
        assert!(g.grant(t, Some(link())).is_err());
    }
    #[test]
    fn stale_ticket_cannot_grant_or_retire_new_attachment() {
        let mut g = PortGate::default();
        let old = granted(&mut g);
        g.retire(old).unwrap();
        g.finish(old, complete()).unwrap();
        let new = g.request(admission(), link()).unwrap();
        assert_ne!(old, new);
        assert!(g.acknowledge_drain(old, Peer::Usb, true).is_err());
        assert!(g.retire(old).is_err());
        assert!(g.finish(old, complete()).is_err());
        assert_eq!(g.phase(), Phase::Draining);
    }
    #[test]
    fn incomplete_cleanup_quarantines_port() {
        for receipt in [
            RetireReceipt { callbacks_drained: false, ..complete() },
            RetireReceipt { irq_quiesced: false, ..complete() },
            RetireReceipt { dma_stopped: false, ..complete() },
            RetireReceipt { mcu_stopped: false, ..complete() },
            RetireReceipt { routing_restored: false, ..complete() },
            RetireReceipt { shared_power_preserved: false, ..complete() },
        ] {
            let mut g = PortGate::default();
            let t = granted(&mut g);
            g.retire(t).unwrap();
            assert_eq!(g.finish(t, receipt), Err(Error::Eio));
            assert_eq!(g.phase(), Phase::Fault);
            assert!(g.request(admission(), link()).is_err());
            assert!(g.finish(t, complete()).is_err());
        }
    }
}
