use std::collections::BTreeSet;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use crate::hardware::{Hardware, discover, sample};
use crate::policy::{self, PowerProfile, rpm_for, thermal_permille};

use crate::profiles::{self, Profile, Profiles, load_profiles};
use crate::{control, runner, ui};
const HELP: &str = "m5-fanctl 0.1.0 — Aurora fan monitoring\n\nUSAGE:\n  m5-fanctl [status]\n  m5-fanctl curve [--profile <low-power|balanced|performance>]\n  m5-fanctl watch    (read-only preview)\n  m5-fanctl control  (root; starts disarmed)\n  m5-fanctl run      (root; follow saved fan rules until quit)\n  m5-fanctl auto     (root; hand back to Aurora)\n  m5-fanctl --help";

enum Command {
    Help,
    Status,
    Curve(Option<PowerProfile>),
    Auto,
    #[cfg(feature = "ipc")]
    ServiceAuto,
    Watch,
    Control,
    Run,
}

fn command() -> Result<Command, &'static str> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let args: Vec<_> = args
        .iter()
        .map(|arg| arg.to_str().unwrap_or("\0"))
        .collect();
    match args.as_slice() {
        ["--help" | "-h"] => Ok(Command::Help),
        [] | ["status"] => Ok(Command::Status),
        ["curve"] => Ok(Command::Curve(None)),
        ["auto"] => Ok(Command::Auto),
        #[cfg(feature = "ipc")]
        ["service-auto"] => Ok(Command::ServiceAuto),
        ["watch"] => Ok(Command::Watch),
        ["control"] => Ok(Command::Control),
        ["run"] => Ok(Command::Run),
        ["curve", "--profile", name] => PowerProfile::parse(name)
            .map(|profile| Command::Curve(Some(profile)))
            .ok_or("expected low-power, balanced or performance"),
        _ => Err("unrecognized command or arguments; see --help"),
    }
}

pub fn main() -> ExitCode {
    match command() {
        Err(err) => {
            eprintln!("m5-fanctl: {err}");
            ExitCode::from(2)
        }
        Ok(cmd) => match run(cmd, &mut io::stdout()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("m5-fanctl: {err}");
                ExitCode::FAILURE
            }
        },
    }
}

fn run(cmd: Command, out: &mut impl Write) -> io::Result<()> {
    if matches!(cmd, Command::Help) {
        writeln!(out, "{HELP}")?;
        #[cfg(feature = "ipc")]
        writeln!(
            out,
            "  m5-fanctl service-auto  (hand back through the desktop service)"
        )?;
        return Ok(());
    }
    #[cfg(feature = "ipc")]
    if matches!(cmd, Command::ServiceAuto) {
        let handoff = || -> zbus::Result<()> {
            let connection = zbus::blocking::Connection::system()?;
            crate::ipc::ControlProxyBlocking::new(&connection)?.auto()
        };
        handoff().map_err(io::Error::other)?;
        return writeln!(
            out,
            "Handoff accepted. Aurora now controls cooling; this is not a stop command."
        );
    }
    if matches!(cmd, Command::Auto | Command::Control | Command::Run) {
        control::require_root()?;
    }
    let hw = discover(Path::new("/sys"))?;
    match cmd {
        Command::Help => unreachable!(),
        #[cfg(feature = "ipc")]
        Command::ServiceAuto => unreachable!(),
        Command::Status => status(&hw, out),
        Command::Curve(profile) => curve(&hw, profile, out),
        Command::Auto => {
            let _lock = control::session_lock()?;
            control::standalone_auto(&hw, out)
        }
        Command::Watch => ui::dashboard(&hw, None),
        Command::Control => {
            let _lock = control::session_lock()?;
            let mut controller = control::Controller::new(&hw);
            ui::dashboard(&hw, Some(&mut controller))
        }
        Command::Run => {
            let _lock = control::session_lock()?;
            let mut controller = control::Controller::new(&hw);
            runner::run(&hw, &mut controller, out)
        }
    }
}

pub(crate) fn optional<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(|| "n/a".into(), |value| value.to_string())
}

pub(crate) fn saved(hw: &Hardware) -> io::Result<Profiles> {
    let fans = hw.fan_pair().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "saved rules need two identified fan channels",
        )
    })?;
    load_profiles(Path::new(profiles::PATH), fans)
}

fn saved_summary(out: &mut impl Write, settings: &io::Result<Profiles>) -> io::Result<()> {
    match settings {
        Ok(profiles) => writeln!(
            out,
            "Saved fan rules: {} (not automatically active)",
            profiles.scope
        ),
        Err(err) => writeln!(out, "Saved fan rules unavailable: {err}"),
    }
}
pub(crate) fn deg(value: i32) -> String {
    format!("{:.1}°C", f64::from(value) / 1000.0)
}

fn status(hw: &Hardware, out: &mut impl Write) -> io::Result<()> {
    let s = sample(hw);
    writeln!(out, "{} · {}", hw.machine, hw.kernel)?;
    writeln!(out, "Active power profile: {}", optional(s.profile))?;
    writeln!(
        out,
        "Kernel fan state: {}/{} · ownership unknown",
        optional(s.state),
        optional(s.state_max)
    )?;
    writeln!(
        out,
        "Raw TCMb: {} · hottest guard sensor: {}",
        optional(s.t_cmb.map(deg)),
        optional(
            s.hottest
                .as_ref()
                .map(|(key, temp)| format!("{key} {}", deg(*temp)))
        )
    )?;
    for (fan, reading) in hw.fans.iter().zip(&s.fans) {
        writeln!(
            out,
            "Fan {}{}: actual {} / target {} RPM · range {}–{} RPM · target access: {}",
            fan.index,
            fan.label
                .as_deref()
                .filter(|label| *label != format!("Fan {}", fan.index))
                .map_or_else(String::new, |label| format!(" ({label})")),
            optional(reading.actual),
            optional(reading.target),
            optional(fan.min),
            optional(fan.max),
            match hw.target_writable(fan.index) {
                Ok(true) => "writable by this process".into(),
                Ok(false) => "not writable by this process".into(),
                Err(err) => format!("n/a ({err})"),
            }
        )?;
    }
    writeln!(
        out,
        "Effective kernel lease: {} · kernel guard: {}",
        optional(s.lease_s.map(|secs| format!("{secs} s"))),
        optional(hw.guard_thresholds().map(|(trip, release)| format!(
            "{} / release below {}",
            deg(trip),
            deg(release)
        )))
    )?;
    writeln!(
        out,
        "Stock model: {}",
        if hw.positive_eligible() {
            "supported"
        } else {
            "unsupported; positive writes disabled"
        }
    )?;
    let settings = saved(hw);
    saved_summary(out, &settings)?;
    for message in hw.diagnostics.iter().chain(&s.diagnostics) {
        writeln!(out, "  ! {message}")?;
    }
    Ok(())
}

fn curve(hw: &Hardware, selected: Option<PowerProfile>, out: &mut impl Write) -> io::Result<()> {
    let settings = saved(hw);
    curve_with_settings(hw, selected, &settings, out)
}

fn curve_with_settings(
    hw: &Hardware,
    selected: Option<PowerProfile>,
    settings: &io::Result<Profiles>,
    out: &mut impl Write,
) -> io::Result<()> {
    let snap = sample(hw);
    let profile = selected.or(snap.profile);
    writeln!(
        out,
        "Active power profile: {} · comparison: {} (preview only)",
        optional(snap.profile),
        optional(profile)
    )?;
    saved_summary(out, settings)?;
    let (Some(fans), Some(limit), Some(profile)) = (hw.fan_pair(), hw.limit_mc, profile) else {
        return writeln!(
            out,
            "Stock calculations unsupported: need verified fan pair, limits and a known profile. See status."
        );
    };
    if !hw.positive_eligible() {
        return writeln!(
            out,
            "Stock calculations unsupported on this kernel or topology. See status."
        );
    }
    let rule = settings
        .as_ref()
        .ok()
        .map(|settings| settings.rule_for(profile));
    let knots = match rule {
        Some(Profile::Curve { points }) => points.as_slice(),
        _ => &[],
    };
    if let Ok(settings) = settings {
        let label = match settings.scope {
            profiles::Scope::OneForAll => "All".into(),
            profiles::Scope::ByProfile => profile.to_string(),
        };
        if let Some(rule) = rule {
            writeln!(
                out,
                "Your override · {label}: {} (saved preview only)",
                rule.mode_name()
            )?;
        }
    }
    let rows: BTreeSet<_> = [59_000, 75_000, 80_000]
        .into_iter()
        .chain((90..=100).map(|deg| deg * 1000))
        .chain(hw.trips.iter().map(|trip| trip.temp_mc))
        .chain(knots.iter().map(|row| row[0] as i32 * 1000))
        .collect();
    writeln!(
        out,
        "Nominal rising thermal request · not measured RPM or the firmware curve"
    )?;
    writeln!(
        out,
        " °C  Kernel base        Aurora · {profile:<11} Base F1/F2    Stock F1/F2   Saved F1/F2"
    )?;
    for temp in rows {
        let state = hw.trips.iter().filter(|trip| temp >= trip.temp_mc).count() as u8;
        let base = thermal_permille(temp, state, PowerProfile::Performance, limit);
        let stock = thermal_permille(temp, state, profile, limit);
        let bar = |value: u16| {
            format!(
                "{:<10} {:>5.1}%",
                if value == 0 {
                    ".".into()
                } else {
                    format!(
                        "{}{}",
                        "#".repeat(usize::from(value / 100)),
                        if value % 100 != 0 { "+" } else { "" }
                    )
                },
                f64::from(value) / 10.0
            )
        };
        let pair = |value| {
            fans.each_ref()
                .map(|fan| rpm_for(fan, value).map_or_else(|| "—".into(), |rpm| rpm.to_string()))
                .join("/")
        };
        let preview = match rule {
            None => "n/a".into(),
            Some(rule) => match policy::targets_for(rule, temp, fans, false) {
                (Some([first, second]), hot) => {
                    format!("{first}/{second}{}", if hot { " MAX" } else { "" })
                }
                (None, _) => "Auto".into(),
            },
        };
        writeln!(
            out,
            "{:>3}  {}  {}  {:>10}    {:>11}   {preview}",
            temp / 1000,
            bar(base),
            bar(stock),
            pair(base),
            pair(stock)
        )?;
    }
    writeln!(
        out,
        "# = 10% of each fan's min–max span; + = partial step; . / — = no thermal request, not forced stop."
    )?;
    writeln!(
        out,
        "Fixed RPM and Curve only: hottest raw guard sensor ≥80°C requests both maxima; when armed, hold until below 75°C. Auto leaves fan control to Aurora."
    )?;
    write!(out, "Trips enter/release below (°C):")?;
    for trip in &hw.trips {
        write!(
            out,
            " {}/{}",
            trip.temp_mc / 1000,
            (trip.temp_mc - trip.hyst_mc) / 1000
        )?;
    }
    writeln!(
        out,
        "\nAurora: 3 s governor period; rises >0.5°C below 95°C advance by one third; falls and ≥95°C are immediate."
    )?;
    writeln!(
        out,
        "Balanced/low-power cap demand within 10°C/4°C of the limit; performance is uncapped."
    )?;
    writeln!(
        out,
        "GPU demand, the SMC floor and the 30 s full-span downward ramp can raise actual targets above this plot."
    )?;
    writeln!(
        out,
        "Zero total demand returns to firmware. Manual requests use a kernel lease ({}); writing 0 is handoff.",
        optional(snap.lease_s.map(|secs| format!("{secs} s")))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hardware::fixture::Fixture, profiles::Scope};

    #[test]
    fn preview_switches_stock_not_shared_override() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let mut settings: Profiles = serde_json::from_str(profiles::EXAMPLE).unwrap();
        settings.scope = Scope::OneForAll;
        let settings = Ok(settings);
        for (profile, stock) in [
            (PowerProfile::Balanced, "—/—"),
            (PowerProfile::Performance, "2949/3120"),
        ] {
            let mut out = Vec::new();
            curve_with_settings(&hw, Some(profile), &settings, &mut out).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("Your override · All: Fixed RPM"));
            assert!(text.contains("Fixed RPM and Curve only"));
            assert!(text.contains("Auto leaves fan control to Aurora."));
            let row = text.lines().find(|line| line.starts_with(" 75 ")).unwrap();
            assert!(row.ends_with(&format!("{stock}   2500/2700")), "{row}");
        }
    }

    #[test]
    fn unreadable_settings_do_not_hide_stock_curve() {
        let fixture = Fixture::new();
        let mut out = Vec::new();
        let problem = Err(io::Error::new(io::ErrorKind::InvalidData, "scope: invalid"));
        curve_with_settings(&fixture.discover(), None, &problem, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Saved fan rules unavailable: scope: invalid"));
        assert!(text.contains("Nominal rising thermal request"));
    }
}
