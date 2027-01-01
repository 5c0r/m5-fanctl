use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, atomic::AtomicBool};
use std::thread;
use std::time::Duration;

use rustix::fs::{Mode, OFlags, open};
use rustix::io::{Errno, write};
use rustix::process::{Pid, geteuid, test_kill_process};
use rustix::time::{ClockId, clock_gettime};
use signal_hook::{
    SigId,
    consts::{SIGHUP, SIGINT, SIGTERM, SIGTSTP},
    flag,
    low_level::unregister,
};

use crate::hardware::{Hardware, Snapshot};
use crate::policy::{PowerProfile, targets_for};
use crate::profiles::{Profile, Profiles};

const SESSION_LOCK: &str = "/run/m5-fanctl.lock";
const GUARD_SERVICE: &str = "aurora-diag-fan-guard.service";
const GUARD_PID: &str = "/run/aurora-diag/fan-guard.pid";
const SAMPLE_LIMIT: Duration = Duration::from_secs(3);

pub fn require_root() -> io::Result<()> {
    if geteuid().is_root() {
        Ok(())
    } else {
        Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "fan control requires effective UID 0",
        ))
    }
}

pub fn session_lock() -> io::Result<File> {
    require_root()?;
    lock_at(Path::new(SESSION_LOCK), 0).map_err(|err| at_path(Path::new(SESSION_LOCK), err))
}

fn lock_at(path: &Path, owner: u32) -> io::Result<File> {
    let parent = fs::symlink_metadata(path.parent().ok_or_else(|| invalid("lock has no parent"))?)?;
    if !parent.is_dir() || parent.uid() != owner || parent.mode() & 0o022 != 0 {
        return Err(invalid("refusing an insecure session-lock directory"));
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let stat = file.metadata()?;
    if !stat.is_file() || stat.uid() != owner || stat.mode() & 0o7777 != 0o600 || stat.nlink() != 1
    {
        return Err(invalid(
            "session lock must be a private, singly linked regular file (0600)",
        ));
    }
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(
            ErrorKind::WouldBlock,
            "another fan-control session holds the lock; use Return to Auto in the desktop app or press 'a' and 'q' in the active terminal",
        )),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

pub fn boottime() -> Duration {
    let time = clock_gettime(ClockId::Boottime);
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

pub struct SignalFlag {
    pub stop: Arc<AtomicBool>,
    ids: Vec<SigId>,
}

impl SignalFlag {
    pub fn register() -> io::Result<Self> {
        let mut signals = Self {
            stop: Arc::new(AtomicBool::new(false)),
            ids: Vec::new(),
        };
        for signal in [SIGINT, SIGTERM, SIGHUP, SIGTSTP] {
            signals
                .ids
                .push(flag::register(signal, Arc::clone(&signals.stop))?);
        }
        Ok(signals)
    }
}

impl Drop for SignalFlag {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            unregister(id);
        }
    }
}

pub fn finish_session(
    controller: Option<&mut Controller<'_>>,
    result: io::Result<()>,
) -> io::Result<()> {
    let cleanup = controller.map_or(Ok(()), Controller::cleanup);
    match (result, cleanup) {
        (Ok(()), other) | (other, Ok(())) => other,
        (Err(err), Err(cleanup)) => Err(io::Error::new(err.kind(), format!("{err}; {cleanup}"))),
    }
}

fn check_competitor() -> io::Result<()> {
    let mut child = Command::new("/usr/bin/systemctl")
        .args(["show", "--property=ActiveState", "--value", GUARD_SERVICE])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|err| context("cannot query Aurora fan guard with /usr/bin/systemctl", err))?;
    let deadline = boottime() + Duration::from_secs(2);
    let status = loop {
        let remaining = deadline.saturating_sub(boottime());
        let failure = if remaining.is_zero() {
            io::Error::new(
                ErrorKind::TimedOut,
                "Aurora fan-guard service query exceeded 2 seconds",
            )
        } else {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    thread::sleep(remaining.min(Duration::from_millis(10)));
                    continue;
                }
                Err(err) => context("cannot wait for Aurora fan-guard service query", err),
            }
        };
        let _ = child.kill();
        let _ = child.wait();
        return Err(failure);
    };
    if !status.success() {
        return Err(io::Error::other(format!(
            "cannot verify {GUARD_SERVICE}: systemctl returned {status}"
        )));
    }
    let mut state = String::new();
    child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing systemctl stdout"))?
        .take(65)
        .read_to_string(&mut state)?;
    if state.len() > 64 {
        return Err(invalid("oversized Aurora fan-guard service state"));
    }
    require_inactive(&state)?;
    check_guard_pid(Path::new(GUARD_PID), test_kill_process)
}

fn require_inactive(state: &str) -> io::Result<()> {
    match state.trim() {
        "inactive" | "failed" => Ok(()),
        state => Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!("cannot take over: {GUARD_SERVICE} must be inactive or failed (got {state:?})"),
        )),
    }
}

fn check_guard_pid(
    path: &Path,
    probe: impl FnOnce(Pid) -> rustix::io::Result<()>,
) -> io::Result<()> {
    let result = (|| {
        let file = match open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        if !file.metadata()?.is_file() {
            return Err(invalid("fan-guard PID is not a regular file"));
        }
        let mut text = String::new();
        file.take(65).read_to_string(&mut text)?;
        let pid = text.trim();
        if !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid("malformed fan-guard PID"));
        }
        let pid = pid
            .parse::<i32>()
            .ok()
            .filter(|&n| n > 0 && text.len() <= 64)
            .and_then(Pid::from_raw)
            .ok_or_else(|| invalid("malformed fan-guard PID"))?;
        match probe(pid) {
            Ok(()) => Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "cannot take over: Aurora fan-guard process {} is still alive",
                    pid.as_raw_pid()
                ),
            )),
            Err(Errno::SRCH) => Ok(()),
            Err(err) => Err(context("cannot verify fan-guard process", err.into())),
        }
    })();
    result.map_err(|err| at_path(path, err))
}

fn target_path(hw: &Hardware, index: u8) -> io::Result<std::path::PathBuf> {
    let attr = match index {
        1 => "fan1_target",
        2 => "fan2_target",
        _ => {
            return Err(invalid(format!(
                "invalid fan channel {index}; expected 1 or 2"
            )));
        }
    };
    Ok(hw.hwmon.join(attr))
}

fn write_target(hw: &Hardware, index: u8, rpm: u32) -> io::Result<()> {
    write_target_prepared(hw, index, rpm, || Ok(()))
}

fn write_target_prepared(
    hw: &Hardware,
    index: u8,
    rpm: u32,
    before_transfer: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    write_target_with(hw, index, rpm, |path, data| {
        let flags = OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let file = File::from(open(path, flags, Mode::empty())?);
        if !file.metadata()?.is_file() {
            return Err(invalid("target is not a regular sysfs attribute"));
        }
        // If the device was replaced during open, do not write to the new inode.
        hw.validate_identity()?;
        before_transfer()?;
        Ok(write(&file, data)?)
    })
}

fn write_target_with(
    hw: &Hardware,
    index: u8,
    rpm: u32,
    write_once: impl FnOnce(&Path, &[u8]) -> io::Result<usize>,
) -> io::Result<()> {
    let path = target_path(hw, index)?;
    let result = (|| {
        hw.validate_identity()?;
        if rpm != 0 {
            let (min, max) = hw.live_fan_bounds(index)?;
            if !(min..=max).contains(&rpm) {
                return Err(invalid(format!(
                    "{rpm} RPM is outside the live range {min}–{max}"
                )));
            }
        }
        let data = format!("{rpm}\n");
        let bytes = match write_once(&path, data.as_bytes()) {
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                return Err(io::Error::new(
                    ErrorKind::WouldBlock,
                    "EAGAIN: kernel fan guard may be holding control; do not bypass it",
                ));
            }
            result => result?,
        };
        if bytes != data.len() {
            return Err(io::Error::new(
                ErrorKind::WriteZero,
                format!(
                    "short target write ({bytes}/{} bytes); not retried",
                    data.len()
                ),
            ));
        }
        Ok(())
    })();
    result.map_err(|err| at_path(&path, err))
}

/// The caller holds the session lock. This recovery command does not read settings.
pub fn standalone_auto(hw: &Hardware, out: &mut impl Write) -> io::Result<()> {
    standalone_auto_with(hw, out, check_competitor, write_target)
}

fn standalone_auto_with(
    hw: &Hardware,
    out: &mut impl Write,
    check: impl FnOnce() -> io::Result<()>,
    mut write: impl FnMut(&Hardware, u8, u32) -> io::Result<()>,
) -> io::Result<()> {
    hw.validate_identity()?;
    check()?;
    // Neither a failed first channel nor a failed output stream skips the second zero.
    let results = [1, 2].map(|index| write(hw, index, 0));
    let output = (|| {
        for (index, result) in (1..=2).zip(&results) {
            let target = target_path(hw, index)?;
            let input = hw.hwmon.join(format!("fan{index}_input"));
            let read = |path: &Path| match read_rpm(hw, path) {
                Ok(rpm) => format!("{rpm} RPM"),
                Err(err) => format!("n/a ({err})"),
            };
            let handoff = match result {
                Ok(()) => "handoff accepted (not a stop command)".to_owned(),
                Err(err) => format!("release unconfirmed: {err}"),
            };
            writeln!(
                out,
                "Fan {index}: {handoff}; target {}; actual {}",
                read(&target),
                read(&input)
            )?;
        }
        Ok(())
    })();
    let mut errors = None;
    for err in results.into_iter().filter_map(Result::err) {
        append_error(&mut errors, err);
    }
    let mut errors = errors.map(|err| context("release unconfirmed", err));
    if let Err(err) = output {
        append_error(&mut errors, err);
    }
    errors.map_or(Ok(()), Err)
}

fn read_rpm(hw: &Hardware, path: &Path) -> io::Result<u32> {
    let result = (|| {
        hw.validate_identity()?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let file = File::from(open(path, flags, Mode::empty())?);
        if !file.metadata()?.is_file() {
            return Err(invalid("not a regular sysfs attribute"));
        }
        let mut text = String::new();
        file.take(64).read_to_string(&mut text)?;
        text.trim()
            .parse()
            .map_err(|_| invalid("invalid nonnegative RPM readback"))
    })();
    result.map_err(|err| at_path(path, err))
}

pub struct ControlView {
    pub armed: bool,
    pub state: &'static str,
    pub requested: [Option<u32>; 2],
    pub renew_in: Option<Duration>,
    pub fault: Option<String>,
}

struct Armed {
    profiles: Profiles,
    last_sample: Duration,
    lease: Duration,
    hot: bool,
    state: &'static str,
}

enum Handoff {
    NotAttempted,
    InProgress,
    Failed(io::Error),
}

struct Request {
    rpm: u32,
    written_at: Duration,
    lease: Duration,
    handoff: Handoff,
}

impl Request {
    fn expiry(&self, current_lease: Duration) -> Duration {
        self.lease.min(current_lease)
    }

    fn refresh(&self, current_lease: Duration) -> Duration {
        Duration::from_secs(30.min(self.expiry(current_lease).as_secs() / 3))
    }
}

pub struct Controller<'a> {
    hw: &'a Hardware,
    armed: Option<Armed>,
    requests: [Option<Request>; 2],
    fault: Option<String>,
    positive_write_guard: Option<Box<dyn Fn() -> io::Result<()> + 'a>>,
    #[cfg(test)]
    test_io: Option<tests::TestIo>,
}

impl<'a> Controller<'a> {
    pub fn new(hw: &'a Hardware) -> Self {
        Self {
            hw,
            armed: None,
            requests: [None, None],
            fault: None,
            positive_write_guard: None,
            #[cfg(test)]
            test_io: None,
        }
    }

    #[cfg(all(test, feature = "service"))]
    pub(crate) fn for_service_fixture(
        hw: &'a Hardware,
        write: impl FnMut(&Path, &[u8]) -> io::Result<usize> + 'static,
    ) -> Self {
        let mut controller = Self::new(hw);
        controller.test_io = Some(tests::TestIo {
            check: Box::new(|| Ok(())),
            write: Box::new(write),
        });
        controller
    }

    /// Cancel positive writes if the host service is preparing for sleep or shutdown.
    /// The caller must still disarm; the callback is deliberately not consulted for handoff.
    pub fn set_positive_write_guard(&mut self, guard: impl Fn() -> io::Result<()> + 'a) {
        self.positive_write_guard = Some(Box::new(guard));
    }

    /// Arms the supplied snapshot of rules and evaluates this first sample immediately.
    pub fn arm(
        &mut self,
        profiles: Profiles,
        snapshot: &Snapshot,
        now: Duration,
    ) -> io::Result<()> {
        if self.armed.is_some() {
            return Err(invalid(
                "already armed; select Auto before applying another rule",
            ));
        }
        if self.requests.iter().any(Option::is_some) {
            return Err(io::Error::other(
                "release unconfirmed; explicitly select Auto before arming again",
            ));
        }
        let checked = (|| {
            profiles.validate(
                self.hw
                    .fan_pair()
                    .ok_or_else(|| invalid("no verified fan pair"))?,
            )?;
            self.check_competitor()
        })();
        if let Err(err) = checked {
            return self.disarm_with_fault(err);
        }
        self.fault = None;
        self.armed = Some(Armed {
            profiles,
            last_sample: now,
            lease: Duration::ZERO,
            hot: false,
            state: "FOLLOWING / AUTO",
        });
        // The takeover check above also covers any immediate writes from this sample.
        self.advance(snapshot, now, false)
    }

    pub fn tick(&mut self, snapshot: &Snapshot, now: Duration) -> io::Result<()> {
        self.advance(snapshot, now, true)
    }

    fn advance(
        &mut self,
        snapshot: &Snapshot,
        now: Duration,
        recheck_takeover: bool,
    ) -> io::Result<()> {
        match self.step(snapshot, now, recheck_takeover) {
            Ok(true) => Ok(()),
            Ok(false) => {
                self.attempt_handoff(false);
                match self.pending_handoff() {
                    Some(err) => self.disarm_with_fault(err),
                    None => Ok(()),
                }
            }
            Err(err) => {
                self.armed = None;
                self.attempt_handoff(false);
                let err = match self.pending_handoff() {
                    Some(handoff) => io::Error::new(err.kind(), format!("{err}; {handoff}")),
                    None => err,
                };
                self.disarm_with_fault(err)
            }
        }
    }

    // False means the selected rule delegates to the kernel this sample.
    fn step(
        &mut self,
        snapshot: &Snapshot,
        now: Duration,
        recheck_takeover: bool,
    ) -> io::Result<bool> {
        let Some(armed) = &mut self.armed else {
            return Ok(true);
        };
        let gap = now
            .checked_sub(armed.last_sample)
            .ok_or_else(|| invalid("boottime moved backwards"))?;
        if gap > SAMPLE_LIMIT {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                format!(
                    "sample gap {gap:.2?} exceeds 3 seconds (including suspend); won't renew fan leases"
                ),
            ));
        }
        let (profile, hottest_mc, lease) = validate_sample(self.hw, snapshot)?;
        for (i, request) in self.requests.iter().enumerate() {
            let Some(request) = request else { continue };
            if now.saturating_sub(request.written_at) >= request.expiry(lease) {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!("fan {} lease expired; won't renew", i + 1),
                ));
            }
            let readback = snapshot.fans[i].target;
            if readback != Some(request.rpm) {
                return Err(invalid(format!(
                    "fan {} unexpected target: requested {} RPM, read back {readback:?}; another writer or the kernel may be in control",
                    i + 1,
                    request.rpm
                )));
            }
        }
        armed.last_sample = now;
        armed.lease = lease;
        let fans = self
            .hw
            .fan_pair()
            .ok_or_else(|| invalid("no verified fan pair"))?;
        let rule = armed.profiles.rule_for(profile);
        let (targets, hot) = targets_for(rule, hottest_mc, fans, armed.hot);
        armed.hot = hot;
        armed.state = match (targets, hot, rule) {
            (None, _, _) => "FOLLOWING / AUTO",
            (_, true, _) => "MAX ≥80°C / release <75°C",
            (_, _, Profile::Fixed { .. }) => "FIXED",
            (_, _, Profile::Curve { .. }) => "CURVE",
            (_, _, Profile::Auto) => "FOLLOWING / AUTO",
        };
        let Some(targets) = targets else {
            return Ok(false);
        };
        if recheck_takeover && self.requests.iter().all(Option::is_none) {
            self.check_competitor()?;
        }
        for (i, rpm) in targets.into_iter().enumerate() {
            let due = self.requests[i].as_ref().is_none_or(|request| {
                request.rpm != rpm
                    || now.saturating_sub(request.written_at) >= request.refresh(lease)
            });
            if due {
                self.write(
                    (i + 1) as u8,
                    Some(Request {
                        rpm,
                        written_at: now,
                        lease,
                        handoff: Handoff::NotAttempted,
                    }),
                )?;
            }
        }
        Ok(true)
    }

    /// Deliberate user handoff. This is the only session operation that retries a failed zero.
    pub fn release(&mut self) -> io::Result<()> {
        self.armed = None;
        self.attempt_handoff(true);
        if let Some(err) = self.pending_handoff() {
            return self.disarm_with_fault(err);
        }
        self.fault = None;
        Ok(())
    }

    /// Exit handoff (including errors and signals); report but don't retry a failed zero.
    pub fn cleanup(&mut self) -> io::Result<()> {
        self.armed = None;
        self.attempt_handoff(false);
        if let Some(err) = self.pending_handoff() {
            if self.fault.is_none() {
                self.fault = Some(err.to_string());
            }
            return Err(err);
        }
        Ok(())
    }

    pub fn view(&self, now: Duration) -> ControlView {
        let renew_in = self.armed.as_ref().and_then(|armed| {
            self.requests
                .iter()
                .flatten()
                .map(|request| {
                    request
                        .refresh(armed.lease)
                        .saturating_sub(now.saturating_sub(request.written_at))
                })
                .min()
        });
        ControlView {
            armed: self.armed.is_some(),
            state: if self.fault.is_some() {
                "FAULT"
            } else {
                self.armed.as_ref().map_or("DISARMED", |armed| armed.state)
            },
            requested: self
                .requests
                .each_ref()
                .map(|request| request.as_ref().map(|request| request.rpm)),
            renew_in,
            fault: self.fault.clone(),
        }
    }

    fn attempt_handoff(&mut self, retry: bool) {
        for i in 0..self.requests.len() {
            let Some(request) = &mut self.requests[i] else {
                continue;
            };
            if !retry && !matches!(request.handoff, Handoff::NotAttempted) {
                continue;
            }
            request.handoff = Handoff::InProgress;
            if let Err(err) = self.write((i + 1) as u8, None) {
                if let Some(request) = &mut self.requests[i] {
                    request.handoff = Handoff::Failed(err);
                }
            } else {
                self.requests[i] = None;
            }
        }
    }

    fn pending_handoff(&self) -> Option<io::Error> {
        let mut pending = None;
        for (i, request) in self.requests.iter().enumerate() {
            let Some(request) = request else { continue };
            let err = match &request.handoff {
                Handoff::Failed(err) => io::Error::new(err.kind(), err.to_string()),
                _ => io::Error::other(format!("fan {} handoff did not complete", i + 1)),
            };
            append_error(&mut pending, err);
        }
        pending.map(|err| context("release unconfirmed", err))
    }

    fn disarm_with_fault(&mut self, err: io::Error) -> io::Result<()> {
        self.armed = None;
        self.fault = Some(err.to_string());
        Err(err)
    }

    fn write(&mut self, index: u8, request: Option<Request>) -> io::Result<()> {
        let rpm = request.as_ref().map_or(0, |request| request.rpm);
        let gate = self.positive_write_guard.as_deref();
        let requests = &mut self.requests;
        let before_transfer = move || {
            if let Some(request) = request {
                if let Some(gate) = gate {
                    gate()?;
                }
                // A failed syscall can leave the driver in manual mode. Track it
                // before transferring, but not if the sleep gate vetoed the write.
                requests[usize::from(index - 1)] = Some(request);
            }
            Ok(())
        };
        #[cfg(test)]
        if let Some(io) = &mut self.test_io {
            return write_target_with(self.hw, index, rpm, |path, data| {
                before_transfer()?;
                (io.write)(path, data)
            });
        }
        write_target_prepared(self.hw, index, rpm, before_transfer)
    }

    fn check_competitor(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if let Some(io) = &mut self.test_io {
            return (io.check)();
        }
        check_competitor()
    }
}

impl Drop for Controller<'_> {
    fn drop(&mut self) {
        self.attempt_handoff(false);
    }
}

fn validate_sample(
    hw: &Hardware,
    snapshot: &Snapshot,
) -> io::Result<(PowerProfile, i32, Duration)> {
    let bad_sample = |reason| match snapshot.diagnostics.first() {
        Some(diag) => invalid(format!("{reason}: {diag}")),
        None => invalid(reason),
    };
    let profile = snapshot
        .profile
        .ok_or_else(|| bad_sample("missing or unsupported power profile"))?;
    let lease = snapshot
        .lease_s
        .filter(|lease| (10..=3600).contains(lease))
        .ok_or_else(|| bad_sample("missing or invalid effective fan lease"))?;
    let hottest = snapshot
        .hottest
        .as_ref()
        .map(|(_, temp)| *temp)
        .filter(|temp| snapshot.guard_complete && (-40_000..=150_000).contains(temp))
        .ok_or_else(|| bad_sample("all seven raw fan-guard temperatures must be valid"))?;
    if snapshot.fans.len() != 2
        || snapshot
            .fans
            .iter()
            .any(|fan| fan.actual.is_none() || fan.target.is_none())
    {
        return Err(bad_sample(
            "both fan RPMs and target readbacks must be readable",
        ));
    }
    if !hw.positive_eligible() {
        return Err(invalid(
            "hardware no longer matches the supported Aurora J716s/T6050 fan-control layout",
        ));
    }
    for index in 1..=2 {
        if !hw.target_writable(index)? {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("fan{index}_target is not writable"),
            ));
        }
    }
    Ok((profile, hottest, Duration::from_secs(lease)))
}

fn append_error(errors: &mut Option<io::Error>, err: io::Error) {
    *errors = Some(match errors.take() {
        Some(previous) => io::Error::new(previous.kind(), format!("{previous}; {err}")),
        None => err,
    });
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.into())
}

fn context(message: &str, err: io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("{message}: {err}"))
}

fn at_path(path: &Path, err: io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("{}: {err}", path.display()))
}

#[cfg(all(test, feature = "terminal"))]
pub(crate) use tests::{controller as fixture_controller, writes as assert_fixture_writes};

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;
    use std::rc::Rc;

    use crate::hardware::{fixture::Fixture, sample};
    use crate::profiles::{EXAMPLE, Scope};

    type TestWriter = dyn FnMut(&Path, &[u8]) -> io::Result<usize>;

    pub(super) struct TestIo {
        pub(super) check: Box<dyn FnMut() -> io::Result<()>>,
        pub(super) write: Box<TestWriter>,
    }

    #[derive(Default)]
    pub(crate) struct Trace {
        checks: usize,
        competing: bool,
        writes: Vec<(PathBuf, u32)>,
        short: Option<(u8, u32)>,
        error: Option<(u8, u32, Errno)>,
    }

    pub(crate) fn controller(hw: &Hardware) -> (Controller<'_>, Rc<RefCell<Trace>>) {
        let trace = Rc::new(RefCell::new(Trace::default()));
        let check_trace = Rc::clone(&trace);
        let write_trace = Rc::clone(&trace);
        let mut controller = Controller::new(hw);
        controller.test_io = Some(TestIo {
            check: Box::new(move || {
                let mut trace = check_trace.borrow_mut();
                trace.checks += 1;
                require_inactive(if trace.competing {
                    "active"
                } else {
                    "inactive"
                })
            }),
            write: Box::new(move |path, data| {
                let mut trace = write_trace.borrow_mut();
                let fan = match path.file_name().unwrap().to_str().unwrap() {
                    "fan1_target" => 1,
                    "fan2_target" => 2,
                    other => panic!("write attempted to unexpected endpoint: {other}"),
                };
                let rpm = std::str::from_utf8(data)
                    .unwrap()
                    .strip_suffix('\n')
                    .unwrap()
                    .parse()
                    .unwrap();
                trace.writes.push((path.to_owned(), rpm));
                if let Some((_, _, errno)) = trace.error.filter(|&(f, r, _)| (f, r) == (fan, rpm)) {
                    return Err(errno.into());
                }
                if trace.short == Some((fan, rpm)) {
                    return Ok(data.len() - 1);
                }
                fs::write(path, data)?;
                Ok(data.len())
            }),
        });
        (controller, trace)
    }

    pub(crate) fn writes(fixture: &Fixture, trace: &Rc<RefCell<Trace>>, expected: &[(u8, u32)]) {
        let expected: Vec<_> = expected
            .iter()
            .map(|(fan, rpm)| (fixture.hwmon.join(format!("fan{fan}_target")), *rpm))
            .collect();
        assert_eq!(trace.borrow().writes, expected);
    }

    fn settings() -> Profiles {
        serde_json::from_str(EXAMPLE).unwrap()
    }

    fn seconds(time: u64) -> Duration {
        Duration::from_secs(time)
    }

    fn tick(control: &mut Controller<'_>, hw: &Hardware, time: u64) -> io::Result<()> {
        control.tick(&sample(hw), seconds(time))
    }

    fn profile(fixture: &Fixture, name: &str) {
        fixture.put(fixture.profile.join("profile"), name);
    }

    #[test]
    fn per_profile_curve_and_hot_guard_follow_live_profile() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let (mut control, trace) = controller(&hw);
        fixture.put(fixture.sensor("TVDG"), "60000\n");
        control.arm(settings(), &sample(&hw), seconds(0)).unwrap();
        assert_eq!(control.view(seconds(0)).requested, [Some(1850), Some(1950)]);
        assert_eq!(control.view(seconds(0)).state, "CURVE");
        // The tachometers remain zero in this fixture: target, not input, is the acknowledgment.
        tick(&mut control, &hw, 1).unwrap();
        fixture.put(fixture.sensor("TVDG"), "54999\n");
        tick(&mut control, &hw, 2).unwrap();
        assert!(control.view(seconds(2)).armed);
        assert_eq!(control.view(seconds(2)).renew_in, None);
        profile(&fixture, "performance");
        tick(&mut control, &hw, 3).unwrap();
        fixture.put(fixture.sensor("TVDG"), "80000\n");
        assert_eq!(sample(&hw).t_cmb, Some(53_000));
        tick(&mut control, &hw, 4).unwrap();
        profile(&fixture, "balanced");
        fixture.put(fixture.sensor("TVDG"), "75000\n");
        tick(&mut control, &hw, 5).unwrap();
        assert_eq!(control.view(seconds(5)).requested, [Some(5349), Some(5777)]);
        profile(&fixture, "performance");
        fixture.put(fixture.sensor("TVDG"), "74999\n");
        tick(&mut control, &hw, 6).unwrap();
        profile(&fixture, "low-power");
        tick(&mut control, &hw, 7).unwrap();
        fixture.put(fixture.sensor("TVDG"), "80000\n");
        tick(&mut control, &hw, 8).unwrap();
        profile(&fixture, "performance");
        fixture.put(fixture.sensor("TVDG"), "76000\n");
        tick(&mut control, &hw, 9).unwrap();
        writes(
            &fixture,
            &trace,
            &[
                (1, 1850),
                (2, 1950),
                (1, 0),
                (2, 0),
                (1, 3000),
                (2, 3200),
                (1, 5349),
                (2, 5777),
                (1, 3000),
                (2, 3200),
                (1, 0),
                (2, 0),
                (1, 3000),
                (2, 3200),
            ],
        );
        assert_eq!(trace.borrow().checks, 3);
    }

    #[test]
    fn shared_rule_preserves_targets_hot_latch_and_renewal_across_profiles() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let (mut control, trace) = controller(&hw);
        let mut settings = settings();
        settings.scope = Scope::OneForAll;
        fixture.put(fixture.sensor("TVDG"), "60000\n");
        control.arm(settings, &sample(&hw), seconds(0)).unwrap();
        for time in 1..30 {
            if time == 1 {
                profile(&fixture, "performance");
            }
            if time == 2 {
                profile(&fixture, "low-power");
            }
            tick(&mut control, &hw, time).unwrap();
        }
        writes(&fixture, &trace, &[(1, 2500), (2, 2700)]);
        assert_eq!(control.view(seconds(29)).renew_in, Some(seconds(1)));
        // First tick after the deadline refreshes without requiring exact alignment.
        tick(&mut control, &hw, 31).unwrap();
        assert_eq!(control.view(seconds(31)).renew_in, Some(seconds(30)));
        fixture.put(fixture.sensor("TVDG"), "80000\n");
        tick(&mut control, &hw, 32).unwrap();
        profile(&fixture, "balanced");
        fixture.put(fixture.sensor("TVDG"), "76000\n");
        tick(&mut control, &hw, 33).unwrap();
        fixture.put(fixture.sensor("TVDG"), "74999\n");
        tick(&mut control, &hw, 34).unwrap();
        for time in 35..=64 {
            tick(&mut control, &hw, time).unwrap();
        }
        assert_eq!(control.view(seconds(64)).renew_in, Some(seconds(30)));
        writes(
            &fixture,
            &trace,
            &[
                (1, 2500),
                (2, 2700),
                (1, 2500),
                (2, 2700),
                (1, 5349),
                (2, 5777),
                (1, 2500),
                (2, 2700),
                (1, 2500),
                (2, 2700),
            ],
        );
        assert_eq!(trace.borrow().checks, 1);
    }

    #[test]
    fn shared_auto_stays_passive_even_at_high_temperature() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let (mut control, trace) = controller(&hw);
        let settings = Profiles {
            scope: Scope::OneForAll,
            shared: Profile::Auto,
            ..settings()
        };
        fixture.put(fixture.sensor("TVDG"), "83000\n");
        tick(&mut control, &hw, 0).unwrap();
        control.arm(settings, &sample(&hw), seconds(1)).unwrap();
        profile(&fixture, "performance");
        tick(&mut control, &hw, 2).unwrap();
        assert!(control.view(seconds(2)).armed);
        assert_eq!(control.view(seconds(2)).state, "FOLLOWING / AUTO");
        writes(&fixture, &trace, &[]);
    }

    #[test]
    fn service_sleep_gate_cancels_the_second_positive_write_without_blocking_handoff() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let (mut control, trace) = controller(&hw);
        let seen = std::cell::Cell::new(false);
        control.set_positive_write_guard(move || {
            if seen.replace(true) {
                Err(io::Error::new(
                    ErrorKind::Interrupted,
                    "host preparing for sleep",
                ))
            } else {
                Ok(())
            }
        });
        profile(&fixture, "performance");
        let err = control
            .arm(settings(), &sample(&hw), seconds(0))
            .unwrap_err();
        assert!(err.to_string().contains("host preparing for sleep"));
        assert!(!control.view(seconds(0)).armed);
        writes(&fixture, &trace, &[(1, 3000), (1, 0)]);
    }

    #[test]
    fn short_second_write_unwinds_both_channels_without_restarting() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let (mut control, trace) = controller(&hw);
        profile(&fixture, "performance");
        trace.borrow_mut().short = Some((2, 3200));
        let err = control
            .arm(settings(), &sample(&hw), seconds(0))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WriteZero);
        assert!(err.to_string().contains("fan2_target: short target write"));
        let view = control.view(seconds(0));
        assert!(!view.armed);
        assert_eq!(view.state, "FAULT");
        assert_eq!(view.requested, [None, None]);
        assert!(view.fault.unwrap().contains("short target write"));
        tick(&mut control, &hw, 1).unwrap();
        control.cleanup().unwrap();
        drop(control);
        writes(&fixture, &trace, &[(1, 3000), (2, 3200), (1, 0), (2, 0)]);
    }

    #[test]
    fn release_eagain_is_reported_and_only_explicit_auto_retries() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let (mut control, trace) = controller(&hw);
        profile(&fixture, "performance");
        control.arm(settings(), &sample(&hw), seconds(0)).unwrap();
        trace.borrow_mut().error = Some((1, 0, Errno::AGAIN));
        profile(&fixture, "low-power");
        let err = tick(&mut control, &hw, 1).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        let view = control.view(seconds(1));
        assert!(!view.armed);
        assert_eq!(view.requested, [Some(3000), None]);
        let fault = view.fault.unwrap();
        assert!(fault.contains("release unconfirmed") && fault.contains("EAGAIN"));
        assert!(control.arm(settings(), &sample(&hw), seconds(2)).is_err());
        tick(&mut control, &hw, 2).unwrap();
        assert!(
            control
                .cleanup()
                .unwrap_err()
                .to_string()
                .contains("EAGAIN")
        );
        writes(&fixture, &trace, &[(1, 3000), (2, 3200), (1, 0), (2, 0)]);
        trace.borrow_mut().error = None;
        control.release().unwrap();
        assert_eq!(control.view(seconds(2)).state, "DISARMED");
        drop(control);
        writes(
            &fixture,
            &trace,
            &[(1, 3000), (2, 3200), (1, 0), (2, 0), (1, 0)],
        );
    }

    #[test]
    fn drop_releases_untouched_leases_but_does_not_repeat_a_failed_zero() {
        for failed in [false, true] {
            let fixture = Fixture::new();
            let hw = fixture.discover();
            let (mut control, trace) = controller(&hw);
            profile(&fixture, "performance");
            control.arm(settings(), &sample(&hw), seconds(0)).unwrap();
            if failed {
                trace.borrow_mut().error = Some((2, 0, Errno::AGAIN));
                assert!(control.release().is_err());
            }
            drop(control);
            writes(&fixture, &trace, &[(1, 3000), (2, 3200), (1, 0), (2, 0)]);
        }
    }

    #[test]
    fn telemetry_conflict_and_time_faults_disarm_without_positive_retry() {
        for reason in [
            "unexpected target",
            "temperatures",
            "readbacks",
            "sample gap",
            "lease expired",
            "power profile",
        ] {
            let fixture = Fixture::new();
            let hw = fixture.discover();
            let (mut control, trace) = controller(&hw);
            profile(&fixture, "performance");
            control.arm(settings(), &sample(&hw), seconds(0)).unwrap();
            let time = match reason {
                "unexpected target" => {
                    fixture.put(fixture.hwmon.join("fan1_target"), "2900\n");
                    1
                }
                "temperatures" => {
                    fixture.put(fixture.sensor("TVDG"), "150001\n");
                    1
                }
                "readbacks" => {
                    fixture.put(fixture.hwmon.join("fan2_target"), "bad\n");
                    1
                }
                "sample gap" => 5,
                "lease expired" => {
                    for second in 1..10 {
                        tick(&mut control, &hw, second).unwrap();
                    }
                    fixture.put(fixture.params.join("fan_lease_s"), "10\n");
                    10
                }
                "power profile" => {
                    profile(&fixture, "unsupported");
                    1
                }
                _ => unreachable!(),
            };
            let err = tick(&mut control, &hw, time).unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
            let view = control.view(seconds(time));
            assert!(!view.armed);
            assert!(view.fault.unwrap().contains(reason));
            tick(&mut control, &hw, time + 1).unwrap();
            writes(&fixture, &trace, &[(1, 3000), (2, 3200), (1, 0), (2, 0)]);
        }
    }

    #[test]
    fn competitor_or_missing_sensor_prevents_takeover() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let (mut control, trace) = controller(&hw);
        profile(&fixture, "low-power");
        trace.borrow_mut().competing = true;
        assert!(
            control
                .arm(settings(), &sample(&hw), seconds(0))
                .unwrap_err()
                .to_string()
                .contains(GUARD_SERVICE)
        );
        trace.borrow_mut().competing = false;
        control.arm(settings(), &sample(&hw), seconds(1)).unwrap();
        trace.borrow_mut().competing = true;
        profile(&fixture, "performance");
        assert!(
            tick(&mut control, &hw, 2)
                .unwrap_err()
                .to_string()
                .contains(GUARD_SERVICE)
        );
        assert!(!control.view(seconds(2)).armed);
        trace.borrow_mut().competing = false;
        fs::remove_file(fixture.sensor("TVDG")).unwrap();
        assert!(
            control
                .arm(settings(), &sample(&hw), seconds(3))
                .unwrap_err()
                .to_string()
                .contains("temperatures")
        );
        writes(&fixture, &trace, &[]);
        assert_eq!(trace.borrow().checks, 4);
    }

    #[test]
    fn detached_controller_is_never_replaced_by_a_different_write_endpoint() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let (mut control, trace) = controller(&hw);
        profile(&fixture, "performance");
        control.arm(settings(), &sample(&hw), seconds(0)).unwrap();
        let link = fixture.root.join("class/hwmon/hwmon17");
        fs::remove_file(&link).unwrap();
        symlink(fixture.root.join("class/hwmon/hwmon2"), &link).unwrap();
        assert!(
            tick(&mut control, &hw, 1)
                .unwrap_err()
                .to_string()
                .contains("release unconfirmed")
        );
        let fault = control.view(seconds(1)).fault.unwrap();
        assert!(fault.contains("fan1_target") && fault.contains("fan2_target"));
        writes(&fixture, &trace, &[(1, 3000), (2, 3200)]);
        assert_eq!(
            fs::read_to_string(fixture.root.join("class/hwmon/hwmon2/fan1_target")).unwrap(),
            "3200\n"
        );
    }

    #[test]
    fn low_level_writer_checks_live_bounds_and_writes_only_exact_existing_target() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        assert!(write_target(&hw, 0, 0).is_err());
        assert!(write_target(&hw, 3, 0).is_err());
        fixture.put(fixture.hwmon.join("fan1_min"), "2000\n");
        assert!(
            write_target(&hw, 1, 1850)
                .unwrap_err()
                .to_string()
                .contains("live range")
        );
        write_target(&hw, 1, 2000).unwrap();
        let fan1 = fixture.hwmon.join("fan1_target");
        let fan2 = fixture.hwmon.join("fan2_target");
        assert_eq!(fs::read_to_string(&fan1).unwrap(), "2000\n");
        assert_eq!(fs::read_to_string(&fan2).unwrap(), "0\n");
        let decoy = fixture.hwmon.join("fan1_input");
        fs::remove_file(&fan1).unwrap();
        symlink(&decoy, &fan1).unwrap();
        assert!(write_target(&hw, 1, 0).is_err());
        assert_eq!(fs::read_to_string(&decoy).unwrap(), "0\n");
        fs::remove_file(&fan1).unwrap();
        assert_eq!(
            write_target(&hw, 1, 0).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert!(!fan1.exists());
        fs::remove_file(fixture.hwmon.join("fan2_max")).unwrap();
        write_target(&hw, 2, 0).unwrap();
    }

    #[test]
    fn standalone_auto_ignores_corrupt_settings_and_bad_telemetry() {
        let fixture = Fixture::new();
        let corrupt = fixture.root.join("var/lib/m5-fanctl/profiles.json");
        fixture.put(&corrupt, "{bad json");
        let hw = fixture.discover();
        fs::remove_file(fixture.params.join("fan_lease_s")).unwrap();
        fs::remove_file(fixture.sensor("TVDG")).unwrap();
        profile(&fixture, "unsupported");
        fixture.put(fixture.hwmon.join("fan1_target"), "7\n");
        fixture.put(fixture.hwmon.join("fan2_target"), "8\n");
        fixture.put(fixture.hwmon.join("fan2_input"), "1675\n");
        let mut out = Vec::new();
        standalone_auto_with(&hw, &mut out, || Ok(()), write_target).unwrap();
        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("Fan 1: handoff accepted"));
        assert!(output.contains(
            "Fan 2: handoff accepted (not a stop command); target 0 RPM; actual 1675 RPM"
        ));
        assert_eq!(fs::read_to_string(&corrupt).unwrap(), "{bad json");
        fs::remove_file(fixture.hwmon.join("fan1_target")).unwrap();
        fixture.put(fixture.hwmon.join("fan2_target"), "8\n");
        let mut out = Vec::new();
        assert_eq!(
            standalone_auto_with(&hw, &mut out, || Ok(()), write_target)
                .unwrap_err()
                .kind(),
            ErrorKind::NotFound
        );
        let output = String::from_utf8(out).unwrap();
        assert!(
            output.contains("Fan 1: release unconfirmed")
                && output.contains("Fan 2: handoff accepted")
        );
        assert_eq!(
            fs::read_to_string(fixture.hwmon.join("fan2_target")).unwrap(),
            "0\n"
        );
    }

    #[test]
    fn session_lock_is_exclusive_and_rejects_unsafe_storage() {
        let temp = tempfile::tempdir().unwrap();
        let owner = geteuid().as_raw();
        let path = temp.path().join("lock");
        let file = lock_at(&path, owner).unwrap();
        let err = lock_at(&path, owner).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::WouldBlock);
        assert!(err.to_string().contains("'a'") && err.to_string().contains("'q'"));
        drop(file);
        drop(lock_at(&path, owner).unwrap());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(lock_at(&path, owner).is_err());
        fs::remove_file(&path).unwrap();
        let other = temp.path().join("other");
        fs::write(&other, "untouched").unwrap();
        symlink(&other, &path).unwrap();
        assert!(lock_at(&path, owner).is_err());
        assert_eq!(fs::read_to_string(&other).unwrap(), "untouched");
    }

    #[test]
    fn competitor_evidence_is_fail_closed() {
        assert!(require_inactive("inactive\n").is_ok());
        assert!(require_inactive("failed\n").is_ok());
        for state in ["active", "activating", "unknown", ""] {
            assert!(require_inactive(state).is_err());
        }
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fan-guard.pid");
        check_guard_pid(&path, |_| panic!("missing PID must not be probed")).unwrap();
        for text in ["0\n", "-1\n", "+45\n", "45 junk", "not a pid"] {
            fs::write(&path, text).unwrap();
            assert!(
                check_guard_pid(&path, |_| panic!("malformed PID must not be probed")).is_err()
            );
        }
        fs::write(&path, "45\n").unwrap();
        assert!(
            check_guard_pid(&path, |pid| {
                assert_eq!(pid.as_raw_pid(), 45);
                Ok(())
            })
            .is_err()
        );
        assert!(check_guard_pid(&path, |_| Err(Errno::PERM)).is_err());
        assert!(check_guard_pid(&path, |_| Err(Errno::SRCH)).is_ok());
    }
}
