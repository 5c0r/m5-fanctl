use std::cell::Cell;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::control::{Controller, boottime, standalone_auto};
use crate::hardware::{Fan, Hardware, sample};
use crate::ipc::ServiceState;
use crate::profiles::{PATH, Profiles, load_profiles, parse_profiles, save_profiles};
use futures_channel::oneshot;
use zbus::fdo;

use super::gate::{Gate, Phase, Ticket};
use super::logind::Logind;

#[cfg(test)]
#[path = "worker_fixture.rs"]
mod worker_fixture;

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const WRITE_QUEUE: usize = 3;

pub(super) enum Mutation {
    Save {
        expected_revision: u64,
        json: String,
    },
    Apply {
        expected_revision: u64,
    },
    Auto,
}

struct Request {
    mutation: Mutation,
    ticket: Ticket,
    reply: oneshot::Sender<fdo::Result<u64>>,
}

pub(super) struct Client {
    pub(super) gate: Arc<Gate>,
    state: Arc<Mutex<ServiceState>>,
    writes: SyncSender<Request>,
    auto: SyncSender<Request>,
    worker: thread::Thread,
}

impl Client {
    pub(super) fn state(&self) -> ServiceState {
        self.state.lock().unwrap().clone()
    }

    pub(super) async fn submit(&self, ticket: Ticket, mutation: Mutation) -> fdo::Result<u64> {
        self.gate.check(ticket).map_err(failed)?;
        let queue = if matches!(mutation, Mutation::Auto) {
            &self.auto
        } else {
            &self.writes
        };
        let (reply, result) = oneshot::channel();
        enqueue(
            queue,
            Request {
                mutation,
                ticket,
                reply,
            },
        )?;
        self.worker.unpark();
        result.await.map_err(|_| stopped())?
    }
}

fn enqueue(queue: &SyncSender<Request>, request: Request) -> fdo::Result<()> {
    queue.try_send(request).map_err(|err| match err {
        TrySendError::Full(_) => {
            fdo::Error::LimitsExceeded("fan-control write queue is full".into())
        }
        TrySendError::Disconnected(_) => stopped(),
    })
}

fn stopped() -> fdo::Error {
    fdo::Error::Failed("fan-control worker stopped".into())
}

fn failed(err: io::Error) -> fdo::Error {
    fdo::Error::Failed(err.to_string())
}

trait Host {
    fn load(&self, fans: &[Fan; 2]) -> io::Result<Profiles>;
    fn save(&self, profiles: &Profiles) -> io::Result<()>;
    fn inhibit_sleep(&self, gate: &Gate, ticket: Ticket) -> io::Result<()>;
    fn recover_auto(&self, hw: &Hardware) -> io::Result<()>;
    fn controller<'a>(&self, hw: &'a Hardware) -> Controller<'a> {
        Controller::new(hw)
    }
}

struct SystemHost(Logind);

impl Host for SystemHost {
    fn load(&self, fans: &[Fan; 2]) -> io::Result<Profiles> {
        load_profiles(Path::new(PATH), fans)
    }

    fn save(&self, profiles: &Profiles) -> io::Result<()> {
        save_profiles(Path::new(PATH), profiles)
    }

    fn inhibit_sleep(&self, gate: &Gate, ticket: Ticket) -> io::Result<()> {
        async_io::block_on(self.0.inhibit_sleep(gate, ticket))
    }

    fn recover_auto(&self, hw: &Hardware) -> io::Result<()> {
        standalone_auto(hw, &mut io::sink())
    }
}

pub(super) fn start(
    hw: Hardware,
    lock: File,
    logind: Logind,
    gate: Arc<Gate>,
) -> io::Result<(Client, JoinHandle<io::Result<()>>)> {
    start_with(hw, lock, SystemHost(logind), gate)
}

fn start_with(
    hw: Hardware,
    lock: File,
    host: impl Host + Send + 'static,
    gate: Arc<Gate>,
) -> io::Result<(Client, JoinHandle<io::Result<()>>)> {
    let (writes, write_rx) = mpsc::sync_channel(WRITE_QUEUE);
    let (auto, auto_rx) = mpsc::sync_channel(1);
    let mut state = ServiceState::monitor(&hw, sample(&hw), read_profiles(&hw, &host));
    // The lock serializes service instances, and an old client's revision must
    // not match the first configuration of a replacement instance.
    state.revision = boottime().as_nanos().try_into().unwrap_or(u64::MAX);
    state.update_control(&Controller::new(&hw).view(boottime()));
    let published = Arc::new(Mutex::new(state.clone()));

    let worker_gate = Arc::clone(&gate);
    let worker_state = Arc::clone(&published);
    let worker = thread::Builder::new()
        .name("fan-control".into())
        .spawn(move || {
            let _lock = lock;
            let armed_ticket = Cell::new(None);
            let mut controller = host.controller(&hw);
            controller.set_positive_write_guard(|| {
                let ticket = armed_ticket
                    .get()
                    .ok_or_else(|| io::Error::other("no active Apply ticket"))?;
                worker_gate.check_held(ticket)
            });
            Worker {
                hw: &hw,
                host: &host,
                gate: &worker_gate,
                armed_ticket: &armed_ticket,
                controller,
                state,
                published: &worker_state,
                fault: None,
                recovery_needed: false,
            }
            .run(write_rx, auto_rx)
        })?;
    let client = Client {
        gate,
        state: published,
        writes,
        auto,
        worker: worker.thread().clone(),
    };
    Ok((client, worker))
}

struct Worker<'a> {
    hw: &'a Hardware,
    host: &'a dyn Host,
    gate: &'a Gate,
    armed_ticket: &'a Cell<Option<Ticket>>,
    controller: Controller<'a>,
    state: ServiceState,
    published: &'a Mutex<ServiceState>,
    fault: Option<String>,
    recovery_needed: bool,
}

impl Worker<'_> {
    fn run(mut self, writes: Receiver<Request>, auto: Receiver<Request>) -> io::Result<()> {
        let mut next_sample = boottime() + SAMPLE_INTERVAL;
        loop {
            let phase = self.gate.phase();
            if phase == Phase::Stopped {
                return self.cleanup();
            }
            // Even if sleep and resume both arrived while this thread was busy,
            // the old ticket cannot survive the transition.
            if let Some(ticket) = self.armed_ticket.get() {
                if let Err(err) = self.gate.check_held(ticket) {
                    if phase == Phase::Awake {
                        self.fault = Some(err.to_string());
                    }
                    self.cleanup_after_fault();
                    self.publish();
                }
            }
            if phase == Phase::Awake {
                if let Ok(request) = auto.try_recv() {
                    self.handle(request);
                }
                let now = boottime();
                if now >= next_sample {
                    self.tick();
                    next_sample = now + SAMPLE_INTERVAL;
                }
                match writes.try_recv() {
                    Ok(request) => {
                        self.handle(request);
                        continue;
                    }
                    Err(TryRecvError::Disconnected) => {
                        return self.cleanup();
                    }
                    Err(TryRecvError::Empty) => (),
                }
                thread::park_timeout(next_sample.saturating_sub(boottime()));
            } else {
                // No polling or sysfs I/O after handoff while logind prepares sleep.
                thread::park();
                // Resume wakes the worker for a fresh readback; it never arms it.
                next_sample = boottime();
            }
        }
    }

    fn handle(&mut self, request: Request) {
        if request.reply.is_canceled() {
            return;
        }
        let result = self
            .gate
            .check(request.ticket)
            .map_err(failed)
            .and_then(|()| match request.mutation {
                Mutation::Save {
                    expected_revision,
                    json,
                } => self.save(expected_revision, &json, request.ticket),
                Mutation::Apply { expected_revision } => {
                    self.apply(expected_revision, request.ticket).map(|()| 0)
                }
                Mutation::Auto => self.auto().map(|()| 0),
            });
        self.publish();
        let _ = request.reply.send(result);
    }

    fn tick(&mut self) {
        self.state.snapshot = sample(self.hw);
        if let Some(ticket) = self.armed_ticket.get() {
            // A late sample, unexpected target, failed write or invalid telemetry
            // is latched disarmed by Controller; there is no retry or auto-rearm.
            let now = boottime();
            let result = self
                .gate
                .check_held(ticket)
                .and_then(|()| self.controller.tick(&self.state.snapshot, now));
            if let Err(err) = result {
                if self.gate.phase() == Phase::Awake {
                    self.fault = Some(err.to_string());
                }
                self.cleanup_after_fault();
            }
        }
        if self.armed_ticket.get().is_none() && self.gate.phase() == Phase::Awake {
            self.refresh_profiles();
        }
        self.state.supported = self.hw.positive_eligible();
        self.publish();
    }

    fn save(&mut self, expected_revision: u64, json: &str, ticket: Ticket) -> fdo::Result<u64> {
        if self.armed_ticket.get().is_some() {
            return Err(fdo::Error::Failed(
                "cannot save while armed; select Auto first".into(),
            ));
        }
        self.refresh_profiles();
        check_revision(&self.state, expected_revision)?;
        let fans = self
            .hw
            .fan_pair()
            .ok_or_else(|| fdo::Error::Failed("no verified fan pair".into()))?;
        let profiles =
            parse_profiles(json, fans).map_err(|err| fdo::Error::InvalidArgs(err.to_string()))?;
        let revision = next_revision(self.state.revision)?;
        self.gate.check(ticket).map_err(failed)?;
        self.host.save(&profiles).map_err(failed)?;
        self.state.profiles = Some(profiles);
        self.state.revision = revision;
        Ok(revision)
    }

    fn apply(&mut self, expected_revision: u64, ticket: Ticket) -> fdo::Result<()> {
        if self.armed_ticket.get().is_some() {
            return Err(fdo::Error::Failed(
                "already armed; select Auto before applying again".into(),
            ));
        }
        if self.recovery_needed || self.state.requested.iter().any(Option::is_some) {
            return Err(fdo::Error::Failed(
                "release unconfirmed; explicitly select Auto before arming again".into(),
            ));
        }
        self.refresh_profiles();
        check_revision(&self.state, expected_revision)?;
        let profiles = self
            .state
            .profiles
            .clone()
            .ok_or_else(|| fdo::Error::Failed("no valid saved profiles".into()))?;
        self.gate.check(ticket).map_err(failed)?;
        let result = (|| {
            self.host.inhibit_sleep(self.gate, ticket)?;
            self.armed_ticket.set(Some(ticket));
            let snapshot = sample(self.hw);
            self.gate.check_held(ticket)?;
            self.controller.arm(profiles, &snapshot, boottime())?;
            self.gate.check_held(ticket)
        })();
        if let Err(err) = &result {
            self.fault = Some(err.to_string());
            self.cleanup_after_fault();
        } else {
            self.fault = None;
        }
        if self.gate.phase() == Phase::Awake {
            self.state.snapshot = sample(self.hw);
        }
        result.map_err(failed)
    }

    fn auto(&mut self) -> fdo::Result<()> {
        self.gate.invalidate();
        let owned =
            self.armed_ticket.take().is_some() || self.state.requested.iter().any(Option::is_some);
        let result = if owned {
            self.controller.release()
        } else {
            // Explicit and authorized recovery even after a crash. Never used on
            // startup, sleep, fault or exit; those release only our own requests.
            self.host.recover_auto(self.hw)
        };
        self.gate.close_inhibitor();
        self.recovery_needed = !owned && result.is_err();
        self.fault = result.as_ref().err().map(ToString::to_string);
        if self.gate.phase() == Phase::Awake {
            self.state.snapshot = sample(self.hw);
        }
        result.map_err(failed)
    }

    fn cleanup(&mut self) -> io::Result<()> {
        self.gate.invalidate();
        self.armed_ticket.set(None);
        let result = self.controller.cleanup();
        self.gate.close_inhibitor();
        result
    }

    fn cleanup_after_fault(&mut self) {
        if let Err(err) = self.cleanup() {
            eprintln!("m5-fanctld: {err}; kernel lease is the fallback");
        }
    }

    fn publish(&mut self) {
        self.state.update_control(&self.controller.view(boottime()));
        if let Some(fault) = &self.fault {
            self.state.state = "FAULT".into();
            // Prefer Controller's detail if the handoff itself failed.
            if self.state.fault.is_none() {
                self.state.fault = Some(fault.clone());
            }
        }
        *self.published.lock().unwrap() = self.state.clone();
    }

    fn refresh_profiles(&mut self) {
        let (profiles, error) = match read_profiles(self.hw, self.host) {
            Ok(profiles) => (Some(profiles), None),
            Err(err) => (None, Some(err.to_string())),
        };
        if self.state.profiles != profiles || self.state.config_error != error {
            self.state.profiles = profiles;
            self.state.config_error = error;
            self.state.revision = self.state.revision.saturating_add(1);
        }
    }
}

fn read_profiles(hw: &Hardware, host: &dyn Host) -> io::Result<Profiles> {
    let fans = hw
        .fan_pair()
        .ok_or_else(|| io::Error::other("no verified fan pair for validating saved profiles"))?;
    host.load(fans)
}

fn check_revision(state: &ServiceState, expected: u64) -> fdo::Result<()> {
    if expected != state.revision {
        return Err(fdo::Error::Failed(format!(
            "stale configuration revision ({expected}; current is {}); reload the saved rules",
            state.revision
        )));
    }
    if let Some(err) = &state.config_error {
        return Err(fdo::Error::Failed(format!(
            "saved profiles are invalid: {err}"
        )));
    }
    Ok(())
}

fn next_revision(revision: u64) -> fdo::Result<u64> {
    revision
        .checked_add(1)
        .ok_or_else(|| fdo::Error::Failed("configuration revision exhausted".into()))
}

#[cfg(test)]
pub(super) fn fixture_client() -> Client {
    use std::sync::atomic::AtomicBool;

    let gate = Arc::new(Gate::new(Arc::new(AtomicBool::new(false)), Phase::Awake));
    let (writes, _) = mpsc::sync_channel(WRITE_QUEUE);
    let (auto, _) = mpsc::sync_channel(1);
    let state = ServiceState {
        machine: "fixture".into(),
        kernel: "fixture".into(),
        supported: false,
        snapshot: Default::default(),
        fans: Vec::new(),
        trips: Vec::new(),
        limit_mc: None,
        revision: 45,
        profiles: Some(Profiles::default()),
        config_error: None,
        armed: false,
        state: "DISARMED".into(),
        requested: [None, None],
        renew_in_s: None,
        fault: None,
    };
    Client {
        gate,
        state: Arc::new(Mutex::new(state)),
        writes,
        auto,
        worker: thread::current(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn full_admin_queue_refuses_excess_writes_without_blocking_auto() {
        let (writes, write_rx) = mpsc::sync_channel(WRITE_QUEUE);
        let (auto, auto_rx) = mpsc::sync_channel(1);
        let gate = Gate::new(Arc::new(AtomicBool::new(false)), Phase::Awake);
        let make = |mutation| Request {
            mutation,
            ticket: gate.ticket().unwrap(),
            reply: oneshot::channel().0,
        };
        for expected_revision in 0..WRITE_QUEUE as u64 {
            enqueue(&writes, make(Mutation::Apply { expected_revision })).unwrap();
        }
        assert!(matches!(
            enqueue(
                &writes,
                make(Mutation::Apply {
                    expected_revision: 99
                })
            ),
            Err(fdo::Error::LimitsExceeded(_))
        ));
        enqueue(&auto, make(Mutation::Auto)).unwrap();
        assert!(matches!(
            auto_rx.try_recv().unwrap().mutation,
            Mutation::Auto
        ));
        for expected in 0..WRITE_QUEUE as u64 {
            assert!(
                matches!(write_rx.try_recv().unwrap().mutation, Mutation::Apply { expected_revision } if expected_revision == expected)
            );
        }
    }

    #[test]
    fn a_revision_change_invalidates_an_older_apply_and_corrupt_settings_stay_blocked() {
        let mut state = fixture_client().state();
        let old_revision = state.revision;
        state.revision = next_revision(old_revision).unwrap();
        assert!(check_revision(&state, old_revision).is_err());
        check_revision(&state, state.revision).unwrap();
        state.config_error = Some("invalid rule".into());
        assert!(check_revision(&state, state.revision).is_err());
        assert_eq!(state.revision, old_revision + 1);
    }
}
