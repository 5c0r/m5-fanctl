use std::io;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::control::boottime;
use rustix::time::{ClockId, clock_gettime};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Awake,
    Sleeping,
    Stopped,
}

/// Fence a request from before Polkit through the last positive transfer. Neither a
/// delayed prompt nor a queued command may cross an Auto, fault, or sleep handoff.
#[derive(Clone, Copy)]
pub(super) struct Ticket {
    generation: u64,
    suspend_upper: Duration,
}

impl Ticket {
    fn crossed_suspend(self, suspend_lower: Duration) -> bool {
        // BOOTTIME includes suspend; MONOTONIC does not. Opposite read orders give
        // bounds on the difference even if the thread is preempted between clocks.
        suspend_lower.saturating_sub(self.suspend_upper) > Duration::from_millis(10)
    }
}

struct State {
    phase: Phase,
    generation: u64,
    inhibitor: Option<OwnedFd>,
}

pub(super) struct Gate {
    stop: Arc<AtomicBool>,
    state: Mutex<State>,
}

impl Gate {
    pub(super) fn new(stop: Arc<AtomicBool>, phase: Phase) -> Self {
        Self {
            stop,
            state: Mutex::new(State {
                phase,
                generation: 0,
                inhibitor: None,
            }),
        }
    }

    pub(super) fn phase(&self) -> Phase {
        if self.stop.load(Ordering::Relaxed) {
            Phase::Stopped
        } else {
            self.state.lock().unwrap().phase
        }
    }

    pub(super) fn ticket(&self) -> io::Result<Ticket> {
        let state = self.state.lock().unwrap();
        self.require_awake(&state)?;
        let mono = monotonic();
        Ok(Ticket {
            generation: state.generation,
            suspend_upper: boottime().saturating_sub(mono),
        })
    }

    pub(super) fn check(&self, ticket: Ticket) -> io::Result<()> {
        self.check_locked(&self.state.lock().unwrap(), ticket)
    }

    pub(super) fn hold(&self, ticket: Ticket, fd: OwnedFd) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        self.check_locked(&state, ticket)?;
        if state.inhibitor.is_some() {
            return Err(io::Error::other("sleep inhibitor is already held"));
        }
        state.inhibitor = Some(fd);
        Ok(())
    }

    pub(super) fn check_held(&self, ticket: Ticket) -> io::Result<()> {
        let state = self.state.lock().unwrap();
        self.check_locked(&state, ticket)?;
        if state.inhibitor.is_none() {
            return Err(io::Error::other("sleep inhibitor is not held"));
        }
        Ok(())
    }

    fn require_awake(&self, state: &State) -> io::Result<()> {
        if self.stop.load(Ordering::Relaxed) || state.phase != Phase::Awake {
            Err(io::Error::other(
                "fan-control service is preparing for sleep or stopping",
            ))
        } else {
            Ok(())
        }
    }

    fn check_locked(&self, state: &State, ticket: Ticket) -> io::Result<()> {
        self.require_awake(state)?;
        let boot = boottime();
        if state.generation != ticket.generation
            || ticket.crossed_suspend(boot.saturating_sub(monotonic()))
        {
            return Err(io::Error::other(
                "fan control was interrupted; repeat the operation explicitly",
            ));
        }
        Ok(())
    }

    pub(super) fn invalidate(&self) {
        self.state.lock().unwrap().generation += 1;
    }

    pub(super) fn transition(&self, phase: Phase) {
        let mut state = self.state.lock().unwrap();
        if state.phase != Phase::Stopped && phase != state.phase {
            state.phase = phase;
            state.generation += 1;
        }
    }

    pub(super) fn holds_inhibitor(&self) -> bool {
        self.state.lock().unwrap().inhibitor.is_some()
    }

    pub(super) fn close_inhibitor(&self) {
        drop(self.state.lock().unwrap().inhibitor.take());
    }
}

fn monotonic() -> Duration {
    let t = clock_gettime(ClockId::Monotonic);
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;

    #[test]
    fn sleep_fences_writes_before_releasing_the_inhibitor_and_resume_needs_a_new_ticket() {
        let gate = Gate::new(Arc::new(AtomicBool::new(false)), Phase::Awake);
        let ticket = gate.ticket().unwrap();
        assert!(gate.check_held(ticket).is_err());
        let (inhibitor, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        gate.hold(ticket, inhibitor.into()).unwrap();
        gate.check_held(ticket).unwrap();

        gate.transition(Phase::Sleeping);
        assert!(gate.check_held(ticket).is_err());
        assert_eq!(
            peer.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        gate.close_inhibitor(); // worker closes only after trying the handoff
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        gate.transition(Phase::Awake);
        assert!(gate.check(ticket).is_err());
        assert!(gate.ticket().is_ok());
    }

    #[test]
    fn late_inhibit_reply_cannot_install_after_resume_or_auto() {
        let stop = Arc::new(AtomicBool::new(false));
        let gate = Gate::new(Arc::clone(&stop), Phase::Awake);
        let before_sleep = gate.ticket().unwrap();
        gate.transition(Phase::Sleeping);
        gate.transition(Phase::Awake);
        let (inhibitor, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        assert!(gate.hold(before_sleep, inhibitor.into()).is_err());
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);

        let before_auto = gate.ticket().unwrap();
        gate.invalidate();
        assert!(gate.check(before_auto).is_err());
        let current = gate.ticket().unwrap();
        stop.store(true, Ordering::Relaxed);
        assert!(gate.check(current).is_err());
    }

    #[test]
    fn short_unreported_suspend_invalidates_the_ticket() {
        let ticket = Ticket {
            generation: 0,
            suspend_upper: Duration::from_millis(21),
        };
        assert!(!ticket.crossed_suspend(Duration::from_millis(20)));
        assert!(ticket.crossed_suspend(Duration::from_millis(125)));
    }
}
