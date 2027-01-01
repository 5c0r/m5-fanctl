use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossterm::{
    event::{
        self, Event, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, terminal,
};

use crate::control::{Controller, SignalFlag, boottime, finish_session};
use crate::hardware::{Hardware, Snapshot, sample};
use crate::policy::{PowerProfile, targets_for};
use crate::profiles::{Profile, Profiles, Scope};

const PERIOD: Duration = Duration::from_secs(1);
const POLL: Duration = Duration::from_millis(100);

struct InputMode;

impl Drop for InputMode {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
        let _ = terminal::disable_raw_mode();
    }
}

/// The caller holds the session lock, as it does for the dashboard.
pub(crate) fn run(
    hw: &Hardware,
    controller: &mut Controller<'_>,
    out: &mut impl Write,
) -> io::Result<()> {
    if !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return Err(io::Error::other(
            "run needs a terminal for confirmation and quit; use control for the dashboard",
        ));
    }
    let profiles = crate::saved(hw)?;
    let signals = SignalFlag::register()?;
    preview(hw, &profiles, &sample(hw), out)?;
    if signals.stop.load(Ordering::Relaxed) {
        return Ok(());
    }
    let result = {
        terminal::enable_raw_mode()?;
        let _mode = InputMode;
        execute!(
            out,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                    | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
            )
        )?;
        follow(
            hw,
            controller,
            profiles,
            &signals.stop,
            out,
            boottime,
            |delay| {
                if event::poll(delay)? && !signals.stop.load(Ordering::Relaxed) {
                    event::read().map(Some)
                } else {
                    Ok(None)
                }
            },
        )
    };
    result?;
    writeln!(out, "Exited; no fan override left running by this session.")
}

fn preview(
    hw: &Hardware,
    profiles: &Profiles,
    snapshot: &Snapshot,
    out: &mut impl Write,
) -> io::Result<()> {
    writeln!(out, "Saved fan rules: {} (disarmed)", profiles.scope)?;
    match profiles.scope {
        Scope::OneForAll => describe_rule(out, "All profiles", &profiles.shared)?,
        Scope::ByProfile => {
            for profile in [
                PowerProfile::LowPower,
                PowerProfile::Balanced,
                PowerProfile::Performance,
            ] {
                describe_rule(out, profile, profiles.rule_for(profile))?;
            }
        }
    }
    let proposed = snapshot
        .profile
        .zip(snapshot.hottest.as_ref())
        .zip(hw.fan_pair())
        .filter(|_| snapshot.guard_complete)
        .map_or_else(
            || "unavailable".into(),
            |((name, (_, temp)), fans)| match targets_for(
                profiles.rule_for(name),
                *temp,
                fans,
                false,
            ) {
                (Some([a, b]), hot) => format!("{a}/{b} RPM{}", if hot { " MAX" } else { "" }),
                (None, _) => "Auto (Aurora controls the fans)".into(),
            },
        );
    writeln!(
        out,
        "Active power profile: {} · proposed fan request: {proposed}",
        crate::optional(snapshot.profile)
    )?;
    writeln!(
        out,
        "Fixed RPM and Curve only: fans max at ≥80°C, hold until below 75°C. Auto leaves fan control to Aurora."
    )?;
    writeln!(
        out,
        "Do not run another fan writer; sysfs has no exclusive owner."
    )?;
    writeln!(
        out,
        "Press y to apply. Press q, a, or Ctrl-C to quit and hand back to Aurora."
    )?;
    out.flush()
}

fn describe_rule(
    out: &mut impl Write,
    name: impl std::fmt::Display,
    rule: &Profile,
) -> io::Result<()> {
    write!(out, "  {name}: {}", rule.mode_name())?;
    match rule {
        Profile::Fixed { rpm: [a, b] } => write!(out, " · {a}/{b} RPM")?,
        Profile::Curve { points } => {
            for [temp, a, b] in points {
                write!(out, " · {temp}°C: {a}/{b} RPM")?;
            }
        }
        Profile::Auto => (),
    }
    writeln!(out)
}

fn follow(
    hw: &Hardware,
    controller: &mut Controller<'_>,
    profiles: Profiles,
    stop: &AtomicBool,
    out: &mut impl Write,
    clock: impl Fn() -> Duration,
    mut read: impl FnMut(Duration) -> io::Result<Option<Event>>,
) -> io::Result<()> {
    let result = (|| {
        let mut pending = Some(profiles);
        let mut next = None;
        let mut last_status = None;
        while !stop.load(Ordering::Relaxed) {
            let wait = next.map_or(POLL, |due: Duration| POLL.min(due.saturating_sub(clock())));
            let event = read(wait)?;
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let confirm = match event {
                Some(Event::Key(key)) if key.kind == KeyEventKind::Press => {
                    match (key.code, key.modifiers) {
                        (KeyCode::Char('q' | 'a') | KeyCode::Esc, KeyModifiers::NONE)
                        | (KeyCode::Char('c' | 'z'), KeyModifiers::CONTROL) => break,
                        (KeyCode::Char('y'), KeyModifiers::NONE) => pending.take(),
                        _ => None,
                    }
                }
                _ => None,
            };
            if confirm.is_none() && next.is_none_or(|due| clock() < due) {
                continue;
            }
            let snapshot = sample(hw);
            let now = clock();
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if let Some(profiles) = confirm {
                controller.arm(profiles, &snapshot, now)?;
            } else {
                controller.tick(&snapshot, now)?;
            }
            next = Some(now + PERIOD);
            let view = controller.view(now);
            let status = (snapshot.profile, view.state, view.requested);
            if last_status != Some(status) {
                let [a, b] = view.requested.map(crate::optional);
                write!(
                    out,
                    "{} · {} · request F1/F2: {a}/{b} RPM\r\n",
                    crate::optional(snapshot.profile),
                    view.state
                )?;
                out.flush()?;
                last_status = Some(status);
            }
        }
        Ok(())
    })();
    finish_session(Some(controller), result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::{assert_fixture_writes, fixture_controller},
        hardware::fixture::Fixture,
    };
    use crossterm::event::KeyEvent;
    use std::cell::Cell;

    fn key(ch: char) -> Option<Event> {
        Some(Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )))
    }

    fn fixed() -> Profiles {
        Profiles {
            shared: Profile::Fixed { rpm: [2500, 2700] },
            ..Profiles::default()
        }
    }

    #[test]
    fn fresh_confirmation_required_and_quit_releases_both_requests() {
        for quit in ['q', 'a', 'c'] {
            let fixture = Fixture::new();
            let hw = fixture.discover();
            let (mut controller, trace) = fixture_controller(&hw);
            let mut out = Vec::new();
            let mut events = 0;
            follow(
                &hw,
                &mut controller,
                fixed(),
                &AtomicBool::new(false),
                &mut out,
                || Duration::ZERO,
                |_| {
                    events += 1;
                    match events {
                        1 => Ok(Some(Event::Key(KeyEvent::new_with_kind(
                            KeyCode::Char('y'),
                            KeyModifiers::NONE,
                            KeyEventKind::Repeat,
                        )))),
                        2 => {
                            assert_fixture_writes(&fixture, &trace, &[]);
                            Ok(key('y'))
                        }
                        3 => {
                            assert_fixture_writes(&fixture, &trace, &[(1, 2500), (2, 2700)]);
                            if quit == 'c' {
                                Ok(Some(Event::Key(KeyEvent::new(
                                    KeyCode::Char('c'),
                                    KeyModifiers::CONTROL,
                                ))))
                            } else {
                                Ok(key(quit))
                            }
                        }
                        _ => panic!("quit must leave the session"),
                    }
                },
            )
            .unwrap();
            assert_fixture_writes(&fixture, &trace, &[(1, 2500), (2, 2700), (1, 0), (2, 0)]);
            assert!(
                String::from_utf8(out)
                    .unwrap()
                    .contains("balanced · FIXED · request F1/F2: 2500/2700 RPM")
            );
        }
    }

    #[test]
    fn timer_follows_live_profiles_and_raw_guard_without_keyboard_activity() {
        let fixture = Fixture::new();
        fixture.put(fixture.sensor("TVDG"), "60000\n");
        let hw = fixture.discover();
        let (mut controller, trace) = fixture_controller(&hw);
        let profiles = serde_json::from_str(crate::profiles::EXAMPLE).unwrap();
        let clock = Cell::new(0);
        let mut events = 0;
        let mut out = Vec::new();
        follow(
            &hw,
            &mut controller,
            profiles,
            &AtomicBool::new(false),
            &mut out,
            || Duration::from_secs(clock.get()),
            |_| {
                events += 1;
                clock.set(events - 1);
                match events {
                    1 => return Ok(key('y')),
                    2 => fixture.put(fixture.profile.join("profile"), "performance"),
                    3 => fixture.put(fixture.sensor("TVDG"), "80000\n"),
                    4 => fixture.put(fixture.sensor("TVDG"), "75000\n"),
                    5 => fixture.put(fixture.sensor("TVDG"), "74999\n"),
                    6 => fixture.put(fixture.profile.join("profile"), "low-power"),
                    7 => fixture.put(fixture.sensor("TVDG"), "80000\n"),
                    8 => return Ok(key('q')),
                    _ => panic!("quit must leave the session"),
                }
                Ok(None)
            },
        )
        .unwrap();
        assert_fixture_writes(
            &fixture,
            &trace,
            &[
                (1, 1850),
                (2, 1950),
                (1, 3000),
                (2, 3200),
                (1, 5349),
                (2, 5777),
                (1, 3000),
                (2, 3200),
                (1, 0),
                (2, 0),
            ],
        );
        let log = String::from_utf8(out).unwrap();
        assert!(log.contains("performance · MAX ≥80°C / release <75°C"));
        assert!(log.contains("low-power · FOLLOWING / AUTO"));
    }

    #[test]
    fn signal_or_input_failure_stops_and_releases() {
        for input_fails in [false, true] {
            let fixture = Fixture::new();
            let hw = fixture.discover();
            let (mut controller, trace) = fixture_controller(&hw);
            let stop = AtomicBool::new(false);
            let mut reads = 0;
            let result = follow(
                &hw,
                &mut controller,
                fixed(),
                &stop,
                &mut Vec::new(),
                || Duration::ZERO,
                |_| {
                    reads += 1;
                    if reads == 1 {
                        return Ok(key('y'));
                    }
                    if input_fails {
                        return Err(io::Error::other("terminal input failed"));
                    }
                    stop.store(true, Ordering::Relaxed);
                    Ok(None)
                },
            );
            assert_eq!(result.is_err(), input_fails);
            assert_fixture_writes(&fixture, &trace, &[(1, 2500), (2, 2700), (1, 0), (2, 0)]);
        }
    }

    #[test]
    fn default_auto_or_quitting_before_confirmation_never_writes() {
        for confirm in [false, true] {
            let fixture = Fixture::new();
            let hw = fixture.discover();
            let (mut controller, trace) = fixture_controller(&hw);
            let profiles = if confirm {
                Profiles::default()
            } else {
                fixed()
            };
            let mut events = if confirm { vec!['q', 'y'] } else { vec!['q'] };
            let mut out = Vec::new();
            preview(&hw, &profiles, &sample(&hw), &mut out).unwrap();
            follow(
                &hw,
                &mut controller,
                profiles,
                &AtomicBool::new(false),
                &mut out,
                || Duration::ZERO,
                |_| Ok(key(events.pop().expect("quit must leave the session"))),
            )
            .unwrap();
            assert_fixture_writes(&fixture, &trace, &[]);
            let log = String::from_utf8(out).unwrap();
            assert!(log.contains("Saved fan rules: One for all (disarmed)"));
            assert!(log.contains("Fixed RPM and Curve only"));
            assert!(log.contains("Auto leaves fan control to Aurora."));
            if confirm {
                assert!(log.contains("proposed fan request: Auto (Aurora controls the fans)"));
            }
        }
    }
}
