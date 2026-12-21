// SPDX-License-Identifier: GPL-2.0-only
//! Stage-1 router lifecycle policy; no MMIO or kernel callbacks in this module.
//! Hardware integration must implement RouterBackend and return success only
//! after firmware/clock/PHY effects are confirmed.

use crate::error::{Error, Result};
use crate::hal::{QmpPhyMode, TypecOrientation};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkConfig {
    pub mode: QmpPhyMode,
    pub orientation: TypecOrientation,
    pub cable_gen: u8,
    pub active_cable: bool,
}

impl LinkConfig {
    pub fn validate(self) -> Result<()> {
        // Hamoa USB4 v1: at most Gen3, and an actual attached orientation.
        if self.orientation == TypecOrientation::None
            || !(2..=3).contains(&self.cable_gen)
        {
            return Err(Error::Einval);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AwakeState {
    Idle,
    Link(LinkConfig),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouterState {
    Off,
    Awake(AwakeState),
    Asleep(AwakeState),
    Fault,
}

/// A failed transition may have partially changed hardware. All errors poison
/// the software state except a *confirmed* sleep refusal that left it awake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepOutcome {
    Asleep,
    RefusedStillAwake,
}

/// One exclusive hardware owner, serialized in the integration layer.
/// In particular, stop_link must quiesce native controllers and NHI before
/// relinquishing the PHY; sleep must complete the firmware handshake.
pub trait RouterBackend {
    fn cold_boot_idle(&mut self) -> Result<()>;
    fn start_link(&mut self, link: LinkConfig) -> Result<()>;
    fn stop_link(&mut self) -> Result<()>;
    fn sleep(&mut self, previous: AwakeState) -> Result<SleepOutcome>;
    /// Returns the actual restored state; a cable may have gone away.
    fn resume(&mut self, previous: AwakeState) -> Result<AwakeState>;
    fn power_off(&mut self) -> Result<()>;
}

#[derive(Debug)]
pub struct Router {
    state: RouterState,
    desired: Option<LinkConfig>,
    desired_generation: u64,
    active_generation: u64,
}

impl Default for Router {
    fn default() -> Self {
        Self { state: RouterState::Off, desired: None, desired_generation: 0, active_generation: 0 }
    }
}

impl Router {
    pub fn state(&self) -> RouterState { self.state }

    /// Submit a new attachment event, not a repeated polling sample. Identical
    /// parameters can describe a different physical cable after a detach.
    pub fn set_desired(&mut self, desired: Option<LinkConfig>) -> Result<()> {
        if let Some(link) = desired { link.validate()?; }
        self.desired_generation = self.desired_generation.checked_add(1).ok_or(Error::Erange)?;
        self.desired = desired;
        Ok(())
    }

    fn finish<T>(&mut self, result: Result<T>) -> Result<T> {
        if result.is_err() { self.state = RouterState::Fault; }
        result
    }

    pub fn probe(&mut self, hw: &mut impl RouterBackend) -> Result<()> {
        if self.state != RouterState::Off { return Err(Error::Ebusy); }
        let result = hw.cold_boot_idle();
        self.finish(result)?;
        self.state = RouterState::Awake(AwakeState::Idle);
        Ok(())
    }

    pub fn reconcile(&mut self, hw: &mut impl RouterBackend) -> Result<()> {
        let awake = match self.state {
            RouterState::Awake(state) => state,
            RouterState::Asleep(_) => return Err(Error::Ehostdown),
            RouterState::Off => return Err(Error::Enodev),
            RouterState::Fault => return Err(Error::Eio),
        };

        if let AwakeState::Link(current) = awake {
            if self.desired == Some(current) && self.active_generation == self.desired_generation { return Ok(()); }
            let result = hw.stop_link();
            self.finish(result)?;
            self.state = RouterState::Awake(AwakeState::Idle);
        }
        if let Some(link) = self.desired {
            let result = hw.start_link(link);
            self.finish(result)?;
            self.state = RouterState::Awake(AwakeState::Link(link));
            self.active_generation = self.desired_generation;
        }
        Ok(())
    }

    pub fn suspend(&mut self, hw: &mut impl RouterBackend) -> Result<()> {
        let awake = match self.state {
            RouterState::Awake(state) => state,
            RouterState::Asleep(_) => return Ok(()),
            _ => return Err(Error::Ehostdown),
        };
        let result = hw.sleep(awake);
        match self.finish(result)? {
            SleepOutcome::Asleep => {
                self.state = RouterState::Asleep(awake);
                Ok(())
            }
            SleepOutcome::RefusedStillAwake => Err(Error::Ebusy),
        }
    }

    pub fn resume(&mut self, hw: &mut impl RouterBackend) -> Result<()> {
        let previous = match self.state {
            RouterState::Asleep(state) => state,
            RouterState::Awake(_) => return Ok(()),
            _ => return Err(Error::Ehostdown),
        };
        let result = hw.resume(previous);
        let actual = self.finish(result)?;
        if let AwakeState::Link(link) = actual {
            self.finish(link.validate())?;
        }
        self.state = RouterState::Awake(actual);
        // A lost cable must not trigger re-training an old attachment.
        // A fresh mux callback can request the same link again.
        if let (AwakeState::Link(old), AwakeState::Idle) = (previous, actual) {
            if self.desired == Some(old) && self.active_generation == self.desired_generation {
                self.desired = None;
            }
        }
        // New Type-C events may have arrived during the sleep.
        self.reconcile(hw)
    }

    pub fn remove(&mut self, hw: &mut impl RouterBackend) -> Result<()> {
        match self.state {
            RouterState::Off => return Ok(()),
            RouterState::Asleep(_) | RouterState::Fault => return Err(Error::Ehostdown),
            RouterState::Awake(AwakeState::Link(_)) => {
                let result = hw.stop_link();
                self.finish(result)?;
                self.state = RouterState::Awake(AwakeState::Idle);
            }
            RouterState::Awake(AwakeState::Idle) => {}
        }
        let result = hw.power_off();
        self.finish(result)?;
        self.state = RouterState::Off;
        self.desired = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Mock {
        calls: std::vec::Vec<&'static str>,
        fail_start: bool,
        refuse_sleep: bool,
        gone: bool,
    }
    impl RouterBackend for Mock {
        fn cold_boot_idle(&mut self) -> Result<()> { self.calls.push("probe"); Ok(()) }
        fn start_link(&mut self, _: LinkConfig) -> Result<()> {
            self.calls.push("start");
            if self.fail_start { Err(Error::Eio) } else { Ok(()) }
        }
        fn stop_link(&mut self) -> Result<()> { self.calls.push("stop"); Ok(()) }
        fn sleep(&mut self, _: AwakeState) -> Result<SleepOutcome> {
            self.calls.push("sleep");
            Ok(if self.refuse_sleep { SleepOutcome::RefusedStillAwake } else { SleepOutcome::Asleep })
        }
        fn resume(&mut self, previous: AwakeState) -> Result<AwakeState> {
            self.calls.push("resume");
            Ok(if self.gone { AwakeState::Idle } else { previous })
        }
        fn power_off(&mut self) -> Result<()> { self.calls.push("off"); Ok(()) }
    }
    fn link() -> LinkConfig {
        LinkConfig { mode: QmpPhyMode::Usb4, orientation: TypecOrientation::Normal,
            cable_gen: 3, active_cable: false }
    }
    #[test]
    fn attach_detach_reconnect_remove() {
        let (mut r, mut hw) = (Router::default(), Mock::default());
        r.probe(&mut hw).unwrap();
        r.set_desired(Some(link())).unwrap();
        r.reconcile(&mut hw).unwrap();
        r.reconcile(&mut hw).unwrap();
        r.set_desired(None).unwrap();
        r.reconcile(&mut hw).unwrap();
        r.set_desired(Some(link())).unwrap();
        r.reconcile(&mut hw).unwrap();
        r.remove(&mut hw).unwrap();
        assert_eq!(r.state(), RouterState::Off);
        assert_eq!(hw.calls, ["probe", "start", "stop", "start", "stop", "off"]);
    }
    #[test]
    fn partial_failure_is_fault_not_link() {
        let (mut r, mut hw) = (Router::default(), Mock::default());
        r.probe(&mut hw).unwrap();
        r.set_desired(Some(link())).unwrap();
        hw.fail_start = true;
        assert_eq!(r.reconcile(&mut hw), Err(Error::Eio));
        assert_eq!(r.state(), RouterState::Fault);
        assert_eq!(r.reconcile(&mut hw), Err(Error::Eio));
    }
    #[test]
    fn refused_sleep_remains_awake() {
        let (mut r, mut hw) = (Router::default(), Mock::default());
        r.probe(&mut hw).unwrap();
        hw.refuse_sleep = true;
        assert_eq!(r.suspend(&mut hw), Err(Error::Ebusy));
        assert_eq!(r.state(), RouterState::Awake(AwakeState::Idle));
    }
    #[test]
    fn detach_while_asleep() {
        let (mut r, mut hw) = (Router::default(), Mock::default());
        r.probe(&mut hw).unwrap();
        r.set_desired(Some(link())).unwrap();
        r.reconcile(&mut hw).unwrap();
        r.suspend(&mut hw).unwrap();
        r.set_desired(None).unwrap();
        hw.gone = true;
        r.resume(&mut hw).unwrap();
        assert_eq!(r.state(), RouterState::Awake(AwakeState::Idle));
        assert_eq!(hw.calls, ["probe", "start", "sleep", "resume"]);
    }
    #[test]
    fn stale_attachment_is_not_retrained_on_resume() {
        let (mut r, mut hw) = (Router::default(), Mock::default());
        r.probe(&mut hw).unwrap();
        r.set_desired(Some(link())).unwrap();
        r.reconcile(&mut hw).unwrap();
        r.suspend(&mut hw).unwrap();
        hw.gone = true;
        r.resume(&mut hw).unwrap();
        assert_eq!(r.state(), RouterState::Awake(AwakeState::Idle));
        assert_eq!(hw.calls, ["probe", "start", "sleep", "resume"]);
    }
    #[test]
    fn fresh_identical_attachment_during_sleep_is_not_discarded() {
        let (mut r, mut hw) = (Router::default(), Mock::default());
        r.probe(&mut hw).unwrap();
        r.set_desired(Some(link())).unwrap();
        r.reconcile(&mut hw).unwrap();
        r.suspend(&mut hw).unwrap();
        r.set_desired(None).unwrap();
        r.set_desired(Some(link())).unwrap();
        hw.gone = true;
        r.resume(&mut hw).unwrap();
        assert_eq!(r.state(), RouterState::Awake(AwakeState::Link(link())));
        assert_eq!(hw.calls, ["probe", "start", "sleep", "resume", "start"]);
    }
    #[test]
    fn fresh_identical_attachment_reconciles_old_link() {
        let (mut r, mut hw) = (Router::default(), Mock::default());
        r.probe(&mut hw).unwrap();
        r.set_desired(Some(link())).unwrap();
        r.reconcile(&mut hw).unwrap();
        r.set_desired(None).unwrap();
        r.set_desired(Some(link())).unwrap();
        r.reconcile(&mut hw).unwrap();
        assert_eq!(hw.calls, ["probe", "start", "stop", "start"]);
    }
    #[test]
    fn rejects_gen4_on_hamoa() {
        let mut r = Router::default();
        let mut request = link();
        request.cable_gen = 4;
        assert_eq!(r.set_desired(Some(request)), Err(Error::Einval));
    }
}
