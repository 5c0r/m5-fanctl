use std::fs;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use crate::hardware::fixture::Fixture;
use crate::policy::PowerProfile;
use crate::profiles::{EXAMPLE, load_owned, save_owned};

use super::*;

struct FixtureHost {
    settings: PathBuf,
    endpoints: [PathBuf; 2],
    writes: Arc<Mutex<Vec<(usize, u32)>>>,
    inhibitor_peer: Arc<Mutex<Option<UnixStream>>>,
}

impl Host for FixtureHost {
    fn load(&self, fans: &[Fan; 2]) -> io::Result<Profiles> {
        load_owned(&self.settings, fans, rustix::process::geteuid().as_raw())
    }

    fn save(&self, profiles: &Profiles) -> io::Result<()> {
        save_owned(
            &self.settings,
            profiles,
            rustix::process::geteuid().as_raw(),
        )
    }

    fn inhibit_sleep(&self, gate: &Gate, ticket: Ticket) -> io::Result<()> {
        let (held, peer) = UnixStream::pair()?;
        peer.set_nonblocking(true)?;
        gate.hold(ticket, held.into())?;
        *self.inhibitor_peer.lock().unwrap() = Some(peer);
        Ok(())
    }

    fn recover_auto(&self, _hw: &Hardware) -> io::Result<()> {
        Err(io::Error::other(
            "unexpected unowned recovery in worker fixture",
        ))
    }

    fn controller<'a>(&self, hw: &'a Hardware) -> Controller<'a> {
        let endpoints = self.endpoints.clone();
        let writes = Arc::clone(&self.writes);
        let peer = Arc::clone(&self.inhibitor_peer);
        Controller::for_service_fixture(hw, move |path, data| {
            let index = endpoints
                .iter()
                .position(|end| end == path)
                .expect("worker may only write fixture fan targets");
            // Every transfer, including both handoff writes, precedes the close
            // of the fake logind FD.
            let mut socket = peer.lock().unwrap();
            let held = socket
                .as_mut()
                .expect("an Apply must hold an inhibitor before writing");
            assert_eq!(
                held.read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            let rpm = std::str::from_utf8(data).unwrap().trim().parse().unwrap();
            fs::write(path, data)?;
            writes.lock().unwrap().push((index + 1, rpm));
            Ok(data.len())
        })
    }
}

struct Running {
    client: Client,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl Running {
    fn mutation(&self, mutation: Mutation) -> fdo::Result<u64> {
        let ticket = self.client.gate.ticket().unwrap();
        async_io::block_on(crate::service::logind::timed(
            Duration::from_secs(3),
            "fixture mutation",
            async { Ok(self.client.submit(ticket, mutation).await) },
        ))
        .unwrap()
    }

    fn transition(&self, phase: Phase) {
        self.client.gate.transition(phase);
        self.client.worker.unpark();
    }

    fn stop(&mut self) {
        self.transition(Phase::Stopped);
        let worker = self.worker.take().unwrap();
        until("worker shutdown", || worker.is_finished());
        worker.join().unwrap().unwrap();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.worker.is_some() {
            self.transition(Phase::Stopped);
        }
    }
}

fn until(context: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {context}");
        thread::park_timeout(Duration::from_millis(10));
    }
}

fn assert_closed(stream: &mut UnixStream) {
    until("logind delay FD close", || match stream.read(&mut [0]) {
        Ok(0) => true,
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => false,
        got => panic!("unexpected inhibitor peer result: {got:?}"),
    });
}

fn atomic_text(path: &Path, text: &str) {
    use std::io::Write;
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap()).unwrap();
    temp.write_all(text.as_bytes()).unwrap();
    temp.persist(path).unwrap();
}

#[test]
fn real_worker_saves_applies_ticks_and_disarms_for_auto_and_sleep() {
    exercise_worker("7.4.0-aurora27\n");
}

#[test]
fn aurora29_worker_applies_and_hands_back_without_rearming_on_resume() {
    exercise_worker("7.4.0-aurora29\n");
}

fn exercise_worker(kernel: &str) {
    let fixture = Fixture::new();
    fixture.put("kernel/osrelease", kernel);
    fixture.put(fixture.sensor("TVDG"), "60000\n");
    let hw = fixture.discover();
    let fans = hw.fan_pair().unwrap().clone();
    let settings = fixture.root.join("app-state/profiles.json");
    let endpoints = [1, 2].map(|i| fixture.hwmon.join(format!("fan{i}_target")));
    let writes = Arc::new(Mutex::new(Vec::new()));
    let inhibitor_peer = Arc::new(Mutex::new(None));
    let host = FixtureHost {
        settings: settings.clone(),
        endpoints: endpoints.clone(),
        writes: Arc::clone(&writes),
        inhibitor_peer: Arc::clone(&inhibitor_peer),
    };
    let lock = tempfile::tempfile().unwrap();
    lock.try_lock().unwrap();
    let gate = Arc::new(Gate::new(Arc::new(AtomicBool::new(false)), Phase::Awake));
    let (client, worker) = start_with(hw, lock, host, Arc::clone(&gate)).unwrap();
    let mut running = Running {
        client,
        worker: Some(worker),
    };
    let state = || running.client.state();
    let targets = || {
        endpoints.each_ref().map(|p| {
            fs::read_to_string(p)
                .unwrap()
                .trim()
                .parse::<u32>()
                .unwrap()
        })
    };
    let peer = || {
        inhibitor_peer
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .try_clone()
            .unwrap()
    };
    let apply = |expected_revision| {
        running
            .mutation(Mutation::Apply { expected_revision })
            .unwrap()
    };

    assert!(!state().armed && !settings.exists());
    let revision = running
        .mutation(Mutation::Save {
            expected_revision: state().revision,
            json: EXAMPLE.into(),
        })
        .unwrap();
    let saved = parse_profiles(EXAMPLE, &fans).unwrap();
    assert_eq!(
        load_owned(&settings, &fans, rustix::process::geteuid().as_raw()).unwrap(),
        saved
    );
    assert_eq!(state().profiles.as_ref(), Some(&saved));
    assert!(!state().armed && !gate.holds_inhibitor());
    assert_eq!(targets(), [0, 0]);
    assert!(writes.lock().unwrap().is_empty());

    apply(revision);
    let mut first_delay = peer();
    assert!(state().armed && gate.holds_inhibitor());
    assert_eq!(state().requested, [Some(1850), Some(1950)]);
    assert_eq!(targets(), [1850, 1950]);

    let profile = fixture.profile.join("profile");
    atomic_text(&profile, "performance\n");
    until("one-second worker tick after profile switch", || {
        state().requested == [Some(3000), Some(3200)]
    });
    assert_eq!(targets(), [3000, 3200]);

    running.mutation(Mutation::Auto).unwrap();
    assert_closed(&mut first_delay);
    assert_eq!(targets(), [0, 0]);
    assert!(!state().armed && !gate.holds_inhibitor());

    apply(revision);
    let mut sleep_delay = peer();
    assert_eq!(targets(), [3000, 3200]);
    running.transition(Phase::Sleeping);
    assert_closed(&mut sleep_delay);
    until("published disarmed sleep state", || {
        !state().armed && state().requested == [None, None]
    });
    assert_eq!(targets(), [0, 0]);
    assert!(!gate.holds_inhibitor());

    atomic_text(&profile, "balanced\n");
    running.transition(Phase::Awake);
    until("fresh read after resume", || {
        state().snapshot.profile == Some(PowerProfile::Balanced)
    });
    assert!(!state().armed && !gate.holds_inhibitor());
    assert_eq!(state().requested, [None, None]);
    assert_eq!(state().profiles.as_ref(), Some(&saved));
    assert_eq!(targets(), [0, 0]);
    running.stop();

    assert_eq!(
        *writes.lock().unwrap(),
        [
            (1, 1850),
            (2, 1950),
            (1, 3000),
            (2, 3200),
            (1, 0),
            (2, 0),
            (1, 3000),
            (2, 3200),
            (1, 0),
            (2, 0),
        ]
    );
}
