use std::collections::BTreeSet;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rustix::fs::{Access, AtFlags, CWD, accessat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::policy::PowerProfile;

const DRIVER: &str = "macsmc_hwmon";
// Verified Aurora Fedora releases for the J716s fan ABI and stock model:
// aurora27 = ec75a78, aurora29 = 9a13b0f009c1.
const SUPPORTED_KERNELS: [&str; 2] = ["7.4.0-aurora27", "7.4.0-aurora29"];
const GUARD_KEYS: [&str; 7] = ["TCMb", "TVD0", "TVDA", "TVDG", "TVDM", "TVDP", "TVDc"];
const GUARD_THRESHOLDS: (i32, i32) = (100_000, 90_000);
const PASSIVE_MC: i32 = 100_000;
const BOARD_TRIPS: [Trip; 10] = [
    Trip {
        temp_mc: 65_000,
        hyst_mc: 6_000,
    },
    Trip {
        temp_mc: 68_000,
        hyst_mc: 3_000,
    },
    Trip {
        temp_mc: 71_000,
        hyst_mc: 3_000,
    },
    Trip {
        temp_mc: 74_000,
        hyst_mc: 3_000,
    },
    Trip {
        temp_mc: 77_000,
        hyst_mc: 3_000,
    },
    Trip {
        temp_mc: 80_000,
        hyst_mc: 3_000,
    },
    Trip {
        temp_mc: 83_000,
        hyst_mc: 3_000,
    },
    Trip {
        temp_mc: 86_000,
        hyst_mc: 3_000,
    },
    Trip {
        temp_mc: 89_000,
        hyst_mc: 3_000,
    },
    Trip {
        temp_mc: 92_000,
        hyst_mc: 3_000,
    },
];

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Fan {
    pub index: u8,
    pub label: Option<String>,
    pub min: Option<u32>,
    pub max: Option<u32>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct Trip {
    pub temp_mc: i32,
    pub hyst_mc: i32,
}

#[derive(Debug)]
pub struct Hardware {
    pub fans: Vec<Fan>,
    pub(crate) hwmon: PathBuf,
    pub machine: String,
    pub kernel: String,
    pub trips: Vec<Trip>,
    pub limit_mc: Option<i32>,
    pub diagnostics: Vec<String>,
    sysroot: PathBuf,
    kernel_path: PathBuf,
    class_hwmon: PathBuf,
    hwmon_id: (u64, u64),
    zone: Option<PathBuf>,
    cooling: Option<PathBuf>,
    profile: Option<PathBuf>,
    params: PathBuf,
    guard_thresholds: Option<(i32, i32)>,
    release_verified: bool,
    layout_verified: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct FanReading {
    pub actual: Option<u32>,
    pub target: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Snapshot {
    pub profile: Option<PowerProfile>,
    pub fans: Vec<FanReading>,
    pub t_cmb: Option<i32>,
    pub hottest: Option<(String, i32)>,
    pub guard_complete: bool,
    pub state: Option<u8>,
    pub state_max: Option<u8>,
    pub lease_s: Option<u64>,
    pub diagnostics: Vec<String>,
}

impl Hardware {
    pub fn fan_pair(&self) -> Option<&[Fan; 2]> {
        let fans: &[Fan; 2] = self.fans.as_slice().try_into().ok()?;
        (fans[0].index == 1 && fans[1].index == 2).then_some(fans)
    }

    /// Verified layout for stock calculations and positive requests. A caller
    /// must additionally check the live snapshot and access to both targets.
    pub fn positive_eligible(&self) -> bool {
        if !self.layout_verified || !self.release_eligible() {
            return false;
        }
        let Some(fans) = self.fan_pair() else {
            return false;
        };
        if !matches!(
            unique_device(&self.sysroot.join("class/hwmon"), "hwmon", "name", DRIVER),
            Ok(path) if path == self.class_hwmon
        ) {
            return false;
        }
        // A newly ambiguous or remapped class member must not leave the
        // cached topology eligible for a positive request.
        for (class, prefix, attr, name, cached) in [
            (
                "class/thermal",
                "thermal_zone",
                "type",
                "macsmc_fans",
                &self.zone,
            ),
            (
                "class/thermal",
                "cooling_device",
                "type",
                "macsmc-fans",
                &self.cooling,
            ),
            (
                "class/platform-profile",
                "platform-profile-",
                "name",
                "apple-clpc",
                &self.profile,
            ),
        ] {
            if !matches!(
                named_device(&self.sysroot, class, prefix, attr, name),
                Ok(path) if cached.as_ref() == Some(&path)
            ) {
                return false;
            }
        }
        let Ok(names) = entries(&self.hwmon) else {
            return false;
        };
        let mut diagnostics = Vec::new();
        let indices = fan_indices(&names, &mut diagnostics);
        let guards = guard_sensors(&self.hwmon, &names, &mut diagnostics);
        check_guard_override(&self.params, &mut diagnostics);
        check_profile_choices(self.profile.as_deref(), &mut diagnostics);
        check_thermal_layout(
            self.zone.as_deref(),
            self.cooling.as_deref(),
            &mut diagnostics,
        );
        let thresholds = guard_thresholds(&self.hwmon, &guards, &mut diagnostics);
        diagnostics.is_empty()
            && indices == [1, 2]
            && thresholds == Some(GUARD_THRESHOLDS)
            && passive_limit(&self.hwmon).ok() == Some(PASSIVE_MC)
            && fans.iter().all(|fan| {
                fan.min
                    .zip(fan.max)
                    .is_some_and(|expected| self.live_fan_bounds(fan.index).ok() == Some(expected))
            })
    }

    /// Zero is a handoff. Do not require bounds, good telemetry, or both target
    /// files to exist before the caller can attempt each channel independently.
    pub fn release_eligible(&self) -> bool {
        self.validate_identity().is_ok()
    }

    pub(crate) fn validate_identity(&self) -> io::Result<()> {
        if !self.release_verified || self.fan_pair().is_none() {
            return Err(invalid(
                "fan release requires verified J716s/T6050, Aurora kernel and fan channels 1 and 2",
            ));
        }
        let current_kernel = text(&self.kernel_path)?;
        if !board_compatible(&self.sysroot)?
            || current_kernel != self.kernel
            || !SUPPORTED_KERNELS.contains(&current_kernel.as_str())
        {
            return Err(invalid(
                "board or kernel release no longer matches the verified hardware",
            ));
        }
        self.check_hwmon()
    }

    fn check_hwmon(&self) -> io::Result<()> {
        let resolved = resolve_device(&self.sysroot, &self.class_hwmon)?;
        let metadata = fs::metadata(&resolved)?;
        if resolved != self.hwmon
            || (metadata.dev(), metadata.ino()) != self.hwmon_id
            || text(&resolved.join("name"))? != DRIVER
        {
            return Err(invalid(format!(
                "{}: fan controller identity changed",
                self.class_hwmon.display()
            )));
        }
        Ok(())
    }

    pub fn guard_thresholds(&self) -> Option<(i32, i32)> {
        self.guard_thresholds
    }

    /// Test effective write permission without opening or writing a target.
    /// A successful access check does not imply the driver will accept a write.
    pub(crate) fn target_writable(&self, index: u8) -> io::Result<bool> {
        self.check_hwmon()?;
        self.require_fan(index)?;
        let path = self.hwmon.join(format!("fan{index}_target"));
        let metadata = fs::symlink_metadata(&path).map_err(|e| at_path(&path, e))?;
        if !metadata.file_type().is_file() {
            return Err(invalid(format!(
                "{}: target is not a regular sysfs attribute",
                path.display()
            )));
        }
        match accessat(
            CWD,
            &path,
            Access::WRITE_OK,
            AtFlags::EACCESS | AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(()) => Ok(true),
            Err(Errno::ACCESS | Errno::PERM | Errno::ROFS) => Ok(false),
            Err(err) => Err(at_path(&path, err.into())),
        }
    }

    /// Re-read bounds immediately before a positive write; zero needs no bounds.
    pub(crate) fn live_fan_bounds(&self, index: u8) -> io::Result<(u32, u32)> {
        self.require_fan(index)?;
        let min = number(&self.hwmon.join(format!("fan{index}_min")))?;
        let max = number(&self.hwmon.join(format!("fan{index}_max")))?;
        if valid_bounds(min, max) {
            Ok((min, max))
        } else {
            Err(invalid(format!(
                "fan{index}: expected 0 < min < max RPM, got {min} < {max}"
            )))
        }
    }

    fn require_fan(&self, index: u8) -> io::Result<()> {
        if self.fans.iter().any(|fan| fan.index == index) {
            Ok(())
        } else {
            Err(invalid(format!("fan {index}: not a discovered channel")))
        }
    }
}

pub fn discover(sysroot: &Path) -> io::Result<Hardware> {
    let sysroot = sysroot.canonicalize().map_err(|e| at_path(sysroot, e))?;
    let class_hwmon = unique_device(&sysroot.join("class/hwmon"), "hwmon", "name", DRIVER)?;
    let hwmon = resolve_device(&sysroot, &class_hwmon)?;
    let metadata = fs::metadata(&hwmon)?;
    let mut diagnostics = Vec::new();
    let model_path = sysroot.join("firmware/devicetree/base/model");
    let machine = observe(
        text(&model_path).and_then(|mut model| {
            model.truncate(model.trim_end_matches('\0').len());
            if model.is_empty() {
                Err(invalid(format!(
                    "{}: empty board model",
                    model_path.display()
                )))
            } else {
                Ok(model)
            }
        }),
        &mut diagnostics,
    )
    .unwrap_or_else(|| "n/a".to_owned());
    let kernel_path = if sysroot == Path::new("/sys") {
        PathBuf::from("/proc/sys/kernel/osrelease")
    } else {
        sysroot.join("kernel/osrelease")
    };
    let kernel = observe(text(&kernel_path), &mut diagnostics).unwrap_or_else(|| "n/a".to_owned());
    let board_ok = observe(board_compatible(&sysroot), &mut diagnostics) == Some(true);
    require(
        board_ok,
        "unsupported board: expected apple,j716s and apple,t6050",
        &mut diagnostics,
    );
    let kernel_ok = SUPPORTED_KERNELS.contains(&kernel.as_str());
    if !kernel_ok {
        diagnostics.push(format!(
            "unsupported kernel {kernel}: supported releases are {}",
            SUPPORTED_KERNELS.join(", ")
        ));
    }

    let names = entries(&hwmon)?;
    let mut topology_diagnostics = Vec::new();
    let indices = fan_indices(&names, &mut topology_diagnostics);
    let indices_ok = topology_diagnostics.is_empty() && indices == [1, 2];
    require(
        indices_ok,
        "fan topology: expected exactly channels 1 and 2",
        &mut topology_diagnostics,
    );
    let fans = indices
        .into_iter()
        .map(|index| {
            let label = observe(
                text(&hwmon.join(format!("fan{index}_label"))),
                &mut diagnostics,
            );
            let min = observe(
                number(&hwmon.join(format!("fan{index}_min"))),
                &mut topology_diagnostics,
            );
            let max = observe(
                number(&hwmon.join(format!("fan{index}_max"))),
                &mut topology_diagnostics,
            );
            require(
                min.zip(max)
                    .is_some_and(|(min, max)| valid_bounds(min, max)),
                format!("fan{index}: expected 0 < min < max RPM"),
                &mut topology_diagnostics,
            );
            Fan {
                index,
                label,
                min,
                max,
            }
        })
        .collect();

    let zone = observe(
        named_device(
            &sysroot,
            "class/thermal",
            "thermal_zone",
            "type",
            "macsmc_fans",
        ),
        &mut topology_diagnostics,
    );
    let cooling = observe(
        named_device(
            &sysroot,
            "class/thermal",
            "cooling_device",
            "type",
            "macsmc-fans",
        ),
        &mut topology_diagnostics,
    );
    let profile = observe(
        named_device(
            &sysroot,
            "class/platform-profile",
            "platform-profile-",
            "name",
            "apple-clpc",
        ),
        &mut topology_diagnostics,
    );
    let params = sysroot.join("module/macsmc_hwmon/parameters");
    check_profile_choices(profile.as_deref(), &mut topology_diagnostics);
    let trips = check_thermal_layout(
        zone.as_deref(),
        cooling.as_deref(),
        &mut topology_diagnostics,
    );

    let guards = guard_sensors(&hwmon, &names, &mut topology_diagnostics);
    let guard_thresholds = guard_thresholds(&hwmon, &guards, &mut topology_diagnostics);
    require(
        guard_thresholds == Some(GUARD_THRESHOLDS),
        "expected guard trip/release of 100000/90000 m°C",
        &mut topology_diagnostics,
    );
    check_guard_override(&params, &mut topology_diagnostics);
    let passive = observe(passive_limit(&hwmon), &mut topology_diagnostics);
    require(
        passive == Some(PASSIVE_MC),
        "expected die passive limit of 100000 m°C",
        &mut topology_diagnostics,
    );
    let limit_mc = passive
        .zip(guard_thresholds)
        .map(|(passive, (guard, _))| passive.min(guard));
    let release_verified = board_ok && kernel_ok && indices_ok;
    let layout_verified = release_verified && topology_diagnostics.is_empty();
    diagnostics.extend(topology_diagnostics);

    Ok(Hardware {
        fans,
        hwmon,
        machine,
        kernel,
        trips,
        limit_mc,
        diagnostics,
        sysroot,
        kernel_path,
        class_hwmon,
        hwmon_id: (metadata.dev(), metadata.ino()),
        zone,
        cooling,
        profile,
        params,
        guard_thresholds,
        release_verified,
        layout_verified,
    })
}

pub fn sample(hw: &Hardware) -> Snapshot {
    let mut sample = Snapshot::default();
    let diagnostics = &mut sample.diagnostics;
    sample.lease_s = observe(number::<u32>(&hw.params.join("fan_lease_s")), diagnostics)
        .map(|lease| u64::from(lease.clamp(10, 3600)));
    if let Some(dir) = &hw.profile {
        let path = dir.join("profile");
        sample.profile = observe(
            text(&path).and_then(|value| match value.as_str() {
                "low-power" => Ok(PowerProfile::LowPower),
                "balanced" => Ok(PowerProfile::Balanced),
                "performance" => Ok(PowerProfile::Performance),
                _ => Err(invalid(format!(
                    "{}: unknown profile {value:?}",
                    path.display()
                ))),
            }),
            diagnostics,
        );
    }
    if let Some(dir) = &hw.cooling {
        sample.state_max = observe(number(&dir.join("max_state")), diagnostics);
        let path = dir.join("cur_state");
        sample.state = observe(
            number(&path).and_then(|state| {
                if sample.state_max.is_some_and(|max| state > max) {
                    Err(invalid(format!(
                        "{}: state {state} exceeds max_state",
                        path.display()
                    )))
                } else {
                    Ok(state)
                }
            }),
            diagnostics,
        );
    }
    if observe(hw.check_hwmon(), diagnostics).is_none() {
        sample.fans.resize(hw.fans.len(), FanReading::default());
        return sample;
    }
    sample.fans = hw
        .fans
        .iter()
        .map(|fan| FanReading {
            actual: observe(
                number(&hw.hwmon.join(format!("fan{}_input", fan.index))),
                diagnostics,
            ),
            target: observe(
                number(&hw.hwmon.join(format!("fan{}_target", fan.index))),
                diagnostics,
            ),
        })
        .collect();

    // Read raw SMC sensors, never thermal_zone*/temp (which advances the
    // kernel filter). Re-enumerate labels to fail closed on missing/duplicate keys.
    if let Some(names) = observe(entries(&hw.hwmon), diagnostics) {
        let guards = guard_sensors(&hw.hwmon, &names, diagnostics);
        let mut hottest: Option<(&str, i32)> = None;
        let mut valid = 0;
        for (key, stem) in GUARD_KEYS.into_iter().zip(&guards) {
            let Some(stem) = stem else { continue };
            let path = hw.hwmon.join(format!("{stem}_input"));
            let temp = observe(
                number(&path).and_then(|temp| {
                    if (-40_000..=150_000).contains(&temp) {
                        Ok(temp)
                    } else {
                        Err(invalid(format!(
                            "{} ({key}): {temp} m°C outside sensor range",
                            path.display()
                        )))
                    }
                }),
                diagnostics,
            );
            if let Some(temp) = temp {
                valid += 1;
                if key == "TCMb" {
                    sample.t_cmb = Some(temp);
                }
                if hottest.is_none_or(|(_, max)| temp > max) {
                    hottest = Some((key, temp));
                }
            }
        }
        sample.guard_complete = valid == GUARD_KEYS.len();
        sample.hottest = hottest.map(|(key, temp)| (key.to_owned(), temp));
    }
    sample
}

fn unique_device(dir: &Path, prefix: &str, attr: &str, expected: &str) -> io::Result<PathBuf> {
    let mut found = None;
    for name in entries(dir)? {
        if index(&name, prefix, "").is_none() {
            continue;
        }
        let path = dir.join(name);
        match text(&path.join(attr)) {
            Ok(value) if value == expected => {
                if found.replace(path).is_some() {
                    return Err(invalid(format!(
                        "{}: ambiguous {expected} controller",
                        dir.display()
                    )));
                }
            }
            Ok(_) => (),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    found.ok_or_else(|| {
        io::Error::new(
            ErrorKind::NotFound,
            format!("{}: no {expected} controller", dir.display()),
        )
    })
}

fn named_device(
    sysroot: &Path,
    class: &str,
    prefix: &str,
    attr: &str,
    expected: &str,
) -> io::Result<PathBuf> {
    resolve_device(
        sysroot,
        &unique_device(&sysroot.join(class), prefix, attr, expected)?,
    )
}

fn resolve_device(sysroot: &Path, path: &Path) -> io::Result<PathBuf> {
    let resolved = path.canonicalize().map_err(|e| at_path(path, e))?;
    if resolved.starts_with(sysroot) && resolved.is_dir() {
        Ok(resolved)
    } else {
        Err(invalid(format!(
            "{}: expected a device directory inside sysfs",
            path.display()
        )))
    }
}

fn board_compatible(sysroot: &Path) -> io::Result<bool> {
    let path = sysroot.join("firmware/devicetree/base/compatible");
    let raw = fs::read(&path).map_err(|e| at_path(&path, e))?;
    let Some(list) = raw.strip_suffix(b"\0") else {
        return Err(invalid(format!(
            "{}: expected NUL-terminated device-tree strings",
            path.display()
        )));
    };
    let compatibles = || list.split(|&byte| byte == 0);
    Ok(compatibles().any(|key| key == b"apple,j716s")
        && compatibles().any(|key| key == b"apple,t6050"))
}

fn passive_limit(hwmon: &Path) -> io::Result<i32> {
    let path = hwmon.join("of_node/apple,soc-die-passive-millicelsius");
    let raw = fs::read(&path).map_err(|e| at_path(&path, e))?;
    let bytes = raw.as_slice().try_into().map_err(|_| {
        invalid(format!(
            "{}: expected one big-endian u32 cell",
            path.display()
        ))
    })?;
    i32::try_from(u32::from_be_bytes(bytes))
        .map_err(|_| invalid(format!("{}: temperature exceeds i32", path.display())))
}

fn fan_indices(names: &[String], diagnostics: &mut Vec<String>) -> Vec<u8> {
    let mut indices = BTreeSet::new();
    for name in names {
        if let Some(index) = index(name, "fan", "_input") {
            if let Ok(index) = u8::try_from(index)
                && *name == format!("fan{index}_input")
            {
                indices.insert(index);
            } else {
                diagnostics.push(format!("unsupported fan attribute name {name}"));
            }
        }
    }
    indices.into_iter().collect()
}

fn valid_bounds(min: u32, max: u32) -> bool {
    min > 0 && min < max
}

fn guard_sensors(
    hwmon: &Path,
    names: &[String],
    diagnostics: &mut Vec<String>,
) -> [Option<String>; 7] {
    let mut guards = std::array::from_fn(|_| None);
    let mut duplicate = [false; GUARD_KEYS.len()];
    for name in names {
        if index(name, "temp", "_label").is_none() {
            continue;
        }
        let Some(label) = observe(text(&hwmon.join(name)), diagnostics) else {
            continue;
        };
        let Some(i) = GUARD_KEYS.iter().position(|&key| key == label) else {
            continue;
        };
        if duplicate[i] {
            continue;
        }
        if guards[i].is_some() {
            guards[i] = None;
            duplicate[i] = true;
            diagnostics.push(format!("duplicate guard key {label}"));
        } else {
            guards[i] = name.strip_suffix("_label").map(str::to_owned);
        }
    }
    for (i, key) in GUARD_KEYS.into_iter().enumerate() {
        if guards[i].is_none() && !duplicate[i] {
            diagnostics.push(format!("missing guard key {key}"));
        }
    }
    guards
}

fn guard_thresholds(
    hwmon: &Path,
    guards: &[Option<String>; 7],
    diagnostics: &mut Vec<String>,
) -> Option<(i32, i32)> {
    let mut common = None;
    let mut consistent = true;
    for stem in guards.iter().flatten() {
        let input = hwmon.join(format!("{stem}_input"));
        let metadata = observe(
            fs::symlink_metadata(&input).map_err(|e| at_path(&input, e)),
            diagnostics,
        );
        if let Some(metadata) = metadata {
            require(
                metadata.file_type().is_file(),
                format!("{}: expected a guard sensor attribute", input.display()),
                diagnostics,
            );
        }
        let crit = observe(number(&hwmon.join(format!("{stem}_crit"))), diagnostics);
        // Unlike a thermal trip's hyst attribute, hwmon crit_hyst is absolute.
        let release = observe(
            number(&hwmon.join(format!("{stem}_crit_hyst"))),
            diagnostics,
        );
        match crit.zip(release) {
            Some(pair) if pair.1 < pair.0 && common.is_none_or(|value| value == pair) => {
                common = Some(pair)
            }
            Some(_) => {
                consistent = false;
                diagnostics.push(format!("{stem}: inconsistent guard thresholds"));
            }
            None => consistent = false,
        }
    }
    if consistent && guards.iter().all(Option::is_some) {
        common
    } else {
        None
    }
}

fn check_guard_override(params: &Path, diagnostics: &mut Vec<String>) {
    let value = observe(number::<u32>(&params.join("fan_guard_c")), diagnostics);
    require(
        value == Some(0),
        "expected default fan_guard_c=0",
        diagnostics,
    );
}

fn check_profile_choices(profile: Option<&Path>, diagnostics: &mut Vec<String>) {
    let Some(profile) = profile else { return };
    let path = profile.join("choices");
    let choices = observe(text(&path), diagnostics);
    let expected = ["low-power", "balanced", "performance"];
    let valid = choices.is_some_and(|choices| {
        let words = choices.split_ascii_whitespace();
        words.clone().count() == expected.len()
            && expected
                .iter()
                .all(|want| words.clone().any(|word| word == *want))
    });
    require(
        valid,
        format!(
            "{}: expected low-power, balanced and performance choices",
            path.display()
        ),
        diagnostics,
    );
}

fn check_thermal_layout(
    zone: Option<&Path>,
    cooling: Option<&Path>,
    diagnostics: &mut Vec<String>,
) -> Vec<Trip> {
    if let Some(cooling) = cooling {
        let path = cooling.join("max_state");
        let state = observe(number::<u8>(&path), diagnostics);
        require(
            state == Some(10),
            format!("{}: expected fan cooling states 0–10", path.display()),
            diagnostics,
        );
    }
    let Some(zone) = zone else { return Vec::new() };
    for (attr, expected) in [
        ("type", "macsmc_fans"),
        ("mode", "enabled"),
        ("policy", "step_wise"),
    ] {
        let path = zone.join(attr);
        let observed = observe(text(&path), diagnostics);
        require(
            observed.as_deref() == Some(expected),
            format!("{}: expected {expected}", path.display()),
            diagnostics,
        );
    }
    let Some(names) = observe(entries(zone), diagnostics) else {
        return Vec::new();
    };
    let trip_indices: BTreeSet<_> = names
        .iter()
        .filter_map(|name| {
            ["_type", "_temp", "_hyst"]
                .into_iter()
                .find_map(|suffix| index(name, "trip_point_", suffix))
        })
        .collect();
    let mut trips = Vec::new();
    for &i in &trip_indices {
        let path = zone.join(format!("trip_point_{i}_type"));
        let kind = observe(text(&path), diagnostics);
        require(
            kind.as_deref() == Some("active"),
            format!("{}: expected an active trip", path.display()),
            diagnostics,
        );
        let temp_mc = observe(
            number(&zone.join(format!("trip_point_{i}_temp"))),
            diagnostics,
        );
        let hyst_mc = observe(
            number(&zone.join(format!("trip_point_{i}_hyst"))),
            diagnostics,
        );
        if let Some((temp_mc, hyst_mc)) = temp_mc.zip(hyst_mc) {
            trips.push(Trip { temp_mc, hyst_mc });
        }
    }
    require(
        trips == BOARD_TRIPS && trip_indices.iter().copied().eq(0..10),
        format!(
            "{}: expected the ten J716s active trips and their hysteresis",
            zone.display()
        ),
        diagnostics,
    );
    if let Some(cooling) = cooling {
        let cdev_type = observe(text(&cooling.join("type")), diagnostics);
        require(
            cdev_type.as_deref() == Some("macsmc-fans"),
            format!("{}: expected macsmc-fans cooling device", cooling.display()),
            diagnostics,
        );
        check_bindings(zone, cooling, &names, diagnostics);
    }
    trips
}

fn check_bindings(zone: &Path, cooling: &Path, names: &[String], diagnostics: &mut Vec<String>) {
    let cdev_indices: BTreeSet<_> = names
        .iter()
        .filter_map(|name| index(name, "cdev", "").or_else(|| index(name, "cdev", "_trip_point")))
        .collect();
    let mut bound = BTreeSet::new();
    for &i in &cdev_indices {
        let link = zone.join(format!("cdev{i}"));
        let target = observe(
            fs::read_link(&link)
                .and_then(|dest| zone.join(dest).canonicalize())
                .map_err(|e| at_path(&link, e)),
            diagnostics,
        );
        require(
            target.as_deref() == Some(cooling),
            format!("{}: wrong fan cooling device binding", link.display()),
            diagnostics,
        );
        let path = zone.join(format!("cdev{i}_trip_point"));
        if let Some(trip) = observe(number::<u32>(&path), diagnostics) {
            require(
                bound.insert(trip),
                format!("{}: duplicate binding for trip {trip}", path.display()),
                diagnostics,
            );
        }
    }
    require(
        cdev_indices.len() == BOARD_TRIPS.len() && bound.into_iter().eq(0..10),
        format!(
            "{}: expected one fan cooling binding per active trip",
            zone.display()
        ),
        diagnostics,
    );
}

fn entries(dir: &Path) -> io::Result<Vec<String>> {
    fs::read_dir(dir)
        .map_err(|e| at_path(dir, e))?
        .filter_map(|entry| match entry {
            Ok(entry) => entry.file_name().into_string().ok().map(Ok),
            Err(e) => Some(Err(at_path(dir, e))),
        })
        .collect()
}

fn index(name: &str, prefix: &str, suffix: &str) -> Option<u32> {
    let digits = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
    if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        digits.parse().ok()
    } else {
        None
    }
}

fn text(path: &Path) -> io::Result<String> {
    let mut data = fs::read_to_string(path).map_err(|e| at_path(path, e))?;
    data.truncate(data.trim_end_matches(['\n', '\r']).len());
    if data.is_empty() {
        Err(invalid(format!("{}: empty attribute", path.display())))
    } else {
        Ok(data)
    }
}

fn number<T: std::str::FromStr>(path: &Path) -> io::Result<T> {
    let raw = text(path)?;
    raw.parse()
        .map_err(|_| invalid(format!("{}: invalid integer {raw:?}", path.display())))
}

fn observe<T>(value: io::Result<T>, diagnostics: &mut Vec<String>) -> Option<T> {
    match value {
        Ok(value) => Some(value),
        Err(e) => {
            diagnostics.push(e.to_string());
            None
        }
    }
}

fn require(check: bool, message: impl Into<String>, diagnostics: &mut Vec<String>) {
    if !check {
        diagnostics.push(message.into());
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.into())
}

fn at_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    use std::os::unix::fs::symlink;

    const SENSOR_INDICES: [u32; 7] = [16, 203, 202, 44, 58, 105, 207];

    pub(crate) struct Fixture {
        pub(crate) root: PathBuf,
        pub(crate) hwmon: PathBuf,
        pub(crate) zone: PathBuf,
        pub(crate) cooling: PathBuf,
        pub(crate) profile: PathBuf,
        pub(crate) params: PathBuf,
        _temp: tempfile::TempDir,
    }

    impl Fixture {
        pub(crate) fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let fixture = Self {
                hwmon: root.join("devices/platform/macsmc-hwmon/hwmon/hwmon17"),
                zone: root.join("devices/virtual/thermal/thermal_zone24"),
                cooling: root.join("devices/virtual/thermal/cooling_device19"),
                profile: root.join("devices/platform/apple-clpc/platform-profile-7"),
                params: root.join("module/macsmc_hwmon/parameters"),
                root,
                _temp: temp,
            };
            fixture.put(
                "firmware/devicetree/base/model",
                b"Apple MacBook Pro (16-inch, M5 Pro, 2026)\0",
            );
            fixture.put(
                "firmware/devicetree/base/compatible",
                b"apple,j716s\0apple,t6050\0apple,arm-platform\0",
            );
            fixture.put("kernel/osrelease", "7.4.0-aurora27\n");
            fixture.put(fixture.hwmon.join("name"), "macsmc_hwmon\n");
            fixture.put(
                fixture
                    .hwmon
                    .join("of_node/apple,soc-die-passive-millicelsius"),
                100_000_u32.to_be_bytes(),
            );
            for (fan, max) in [(2, 5777), (1, 5349)] {
                for (attr, val) in [("input", 0), ("target", 0), ("min", 1350), ("max", max)] {
                    fixture.put(
                        fixture.hwmon.join(format!("fan{fan}_{attr}")),
                        format!("{val}\n"),
                    );
                }
                fixture.put(
                    fixture.hwmon.join(format!("fan{fan}_label")),
                    format!("Fan {fan}\n"),
                );
            }
            for (key, i) in GUARD_KEYS.into_iter().zip(SENSOR_INDICES) {
                fixture.put(
                    fixture.hwmon.join(format!("temp{i}_label")),
                    format!("{key}\n"),
                );
                fixture.put(fixture.sensor(key), "53000\n");
                fixture.put(fixture.hwmon.join(format!("temp{i}_crit")), "100000\n");
                fixture.put(fixture.hwmon.join(format!("temp{i}_crit_hyst")), "90000\n");
            }
            fixture.put(fixture.params.join("fan_lease_s"), "120\n");
            fixture.put(fixture.params.join("fan_guard_c"), "0\n");
            for (attr, val) in [
                ("type", "macsmc_fans\n"),
                ("policy", "step_wise\n"),
                ("mode", "enabled\n"),
            ] {
                fixture.put(fixture.zone.join(attr), val);
            }
            for (attr, val) in [
                ("type", "macsmc-fans\n"),
                ("cur_state", "0\n"),
                ("max_state", "10\n"),
            ] {
                fixture.put(fixture.cooling.join(attr), val);
            }
            // Deliberately use binding numbers out of trip order, as these are
            // local to the zone and not cooling device or trip indices.
            for (i, trip) in BOARD_TRIPS.into_iter().enumerate() {
                fixture.put(
                    fixture.zone.join(format!("trip_point_{i}_type")),
                    "active\n",
                );
                fixture.put(
                    fixture.zone.join(format!("trip_point_{i}_temp")),
                    format!("{}\n", trip.temp_mc),
                );
                fixture.put(
                    fixture.zone.join(format!("trip_point_{i}_hyst")),
                    format!("{}\n", trip.hyst_mc),
                );
                let binding = 13 - i;
                symlink(
                    "../cooling_device19",
                    fixture.zone.join(format!("cdev{binding}")),
                )
                .unwrap();
                fixture.put(
                    fixture.zone.join(format!("cdev{binding}_trip_point")),
                    format!("{i}\n"),
                );
            }
            fixture.put(fixture.profile.join("name"), "apple-clpc\n");
            fixture.put(fixture.profile.join("profile"), "balanced\n");
            fixture.put(
                fixture.profile.join("choices"),
                "low-power balanced performance\n",
            );
            for (link, dest) in [
                ("class/hwmon/hwmon17", &fixture.hwmon),
                ("class/thermal/thermal_zone24", &fixture.zone),
                ("class/thermal/cooling_device19", &fixture.cooling),
                (
                    "class/platform-profile/platform-profile-7",
                    &fixture.profile,
                ),
            ] {
                let link = fixture.root.join(link);
                fs::create_dir_all(link.parent().unwrap()).unwrap();
                symlink(dest, link).unwrap();
            }
            fixture.put("class/hwmon/hwmon2/name", "pwm_decoy\n");
            fixture.put("class/hwmon/hwmon2/fan1_input", "3200\n");
            fixture.put("class/hwmon/hwmon2/fan1_target", "3200\n");
            fixture.put("class/hwmon/hwmon2/pwm1", "95\n");
            fixture.put("class/thermal/thermal_zone1/type", "soc-die-thermal\n");
            fixture.put("class/thermal/cooling_device5/type", "cpufreq-cpu0\n");
            fixture
        }

        pub(crate) fn discover(&self) -> Hardware {
            super::discover(&self.root).unwrap()
        }

        pub(crate) fn put(&self, path: impl AsRef<Path>, data: impl AsRef<[u8]>) {
            let path = self.root.join(path);
            assert!(path.starts_with(&self.root));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        }

        pub(crate) fn sensor(&self, key: &str) -> PathBuf {
            let i = GUARD_KEYS
                .iter()
                .position(|&candidate| candidate == key)
                .unwrap();
            self.hwmon.join(format!("temp{}_input", SENSOR_INDICES[i]))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fixture::Fixture, *};
    use crate::policy::{rpm_for, thermal_permille};
    use std::os::unix::fs::symlink;

    #[test]
    fn discovers_j716s_and_reports_zero_targets_as_readings_only() {
        let fx = Fixture::new();
        fx.put(fx.sensor("TCMb"), "51000\n");
        fx.put(fx.sensor("TVDP"), "68000\n");
        // An unreadable/invalid zone temp must not be used, even as a fallback.
        fx.put(fx.zone.join("temp"), "not sampled\n");
        fx.put(fx.cooling.join("cur_state"), "4\n");
        let hw = fx.discover();
        assert_eq!(hw.hwmon, fx.hwmon);
        assert!(hw.machine.contains("M5 Pro"));
        assert_eq!(hw.kernel, "7.4.0-aurora27");
        assert_eq!(hw.guard_thresholds(), Some((100_000, 90_000)));
        assert_eq!(hw.limit_mc, Some(100_000));
        assert!(hw.diagnostics.is_empty(), "{:?}", hw.diagnostics);
        assert!(hw.positive_eligible());
        assert!(hw.release_eligible());
        let fans = hw.fan_pair().unwrap();
        assert_eq!(fans[0].label.as_deref(), Some("Fan 1"));
        assert_eq!(fans[0].min.zip(fans[0].max), Some((1350, 5349)));
        assert_eq!(fans[1].min.zip(fans[1].max), Some((1350, 5777)));
        let snapshot = sample(&hw);
        assert!(
            snapshot.diagnostics.is_empty(),
            "{:?}",
            snapshot.diagnostics
        );
        assert_eq!(
            snapshot.fans,
            [FanReading {
                actual: Some(0),
                target: Some(0)
            }; 2]
        );
        assert!(matches!(snapshot.profile, Some(PowerProfile::Balanced)));
        assert_eq!(snapshot.t_cmb, Some(51_000));
        assert_eq!(snapshot.hottest, Some(("TVDP".to_owned(), 68_000)));
        assert!(snapshot.guard_complete);
        assert_eq!((snapshot.state, snapshot.state_max), (Some(4), Some(10)));
        assert_eq!(snapshot.lease_s, Some(120));
    }

    #[test]
    fn complete_nominal_curve_from_fixture_trips() {
        let hw = Fixture::new().discover();
        let fans = hw.fan_pair().unwrap();
        assert_eq!(
            hw.trips
                .iter()
                .map(|trip| trip.temp_mc - trip.hyst_mc)
                .collect::<Vec<_>>(),
            [
                59_000, 65_000, 68_000, 71_000, 74_000, 77_000, 80_000, 83_000, 86_000, 89_000
            ],
        );
        let output = |temp_mc, profile| {
            let state = hw
                .trips
                .iter()
                .filter(|trip| temp_mc >= trip.temp_mc)
                .count() as u8;
            let demand = thermal_permille(temp_mc, state, profile, hw.limit_mc.unwrap());
            (
                demand,
                [rpm_for(&fans[0], demand), rpm_for(&fans[1], demand)],
            )
        };
        let rows = [
            (59, 0, 0, 0, 0, 0),
            (65, 100, 0, 0, 1749, 1792),
            (68, 200, 0, 0, 2149, 2235),
            (71, 300, 0, 0, 2549, 2678),
            (74, 400, 0, 0, 2949, 3120),
            (75, 400, 0, 0, 2949, 3120),
            (77, 500, 0, 0, 3349, 3563),
            (80, 600, 0, 0, 3749, 4006),
            (83, 700, 0, 0, 4149, 4448),
            (86, 800, 0, 0, 4549, 4891),
            (89, 900, 0, 0, 4949, 5334),
            (90, 900, 0, 0, 4949, 5334),
            (91, 900, 100, 0, 4949, 5334),
            (92, 1000, 200, 0, 5349, 5777),
            (93, 1000, 300, 0, 5349, 5777),
            (94, 1000, 400, 0, 5349, 5777),
            (95, 1000, 500, 0, 5349, 5777),
            (96, 1000, 600, 0, 5349, 5777),
            (97, 1000, 700, 250, 5349, 5777),
            (98, 1000, 800, 500, 5349, 5777),
            (99, 1000, 900, 750, 5349, 5777),
            (100, 1000, 1000, 1000, 5349, 5777),
        ];
        for (temp, base, balanced, low, f1, f2) in rows {
            let temp = temp * 1000;
            let base_rpm = if base == 0 {
                [None, None]
            } else {
                [Some(f1), Some(f2)]
            };
            assert_eq!(
                output(temp, PowerProfile::Performance),
                (base, base_rpm),
                "{temp}"
            );
            assert_eq!(output(temp, PowerProfile::Balanced).0, balanced, "{temp}");
            assert_eq!(output(temp, PowerProfile::LowPower).0, low, "{temp}");
        }
        for temp in [80_000, 90_000] {
            assert_eq!(output(temp, PowerProfile::Balanced).1, [None, None]);
        }
        assert_eq!(
            output(95_000, PowerProfile::Balanced).1,
            [Some(3349), Some(3563)]
        );
        assert_eq!(
            output(98_000, PowerProfile::LowPower).1,
            [Some(3349), Some(3563)]
        );
    }

    #[test]
    fn missing_or_duplicate_controller_never_falls_through_to_pwm_decoy() {
        let fx = Fixture::new();
        fx.put("class/hwmon/hwmon12/name", "macsmc_hwmon\n");
        assert_eq!(
            discover(&fx.root).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        fs::remove_dir_all(fx.root.join("class/hwmon/hwmon12")).unwrap();
        fs::remove_file(fx.root.join("class/hwmon/hwmon17")).unwrap();
        assert_eq!(discover(&fx.root).unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[test]
    fn aurora29_qualifies_without_allowing_a_stale_device_identity() {
        let fx = Fixture::new();
        let aurora27 = fx.discover();
        fx.put("kernel/osrelease", "7.4.0-aurora29\n");
        assert!(!aurora27.release_eligible());
        assert!(!aurora27.positive_eligible());

        let aurora29 = fx.discover();
        assert_eq!(aurora29.kernel, "7.4.0-aurora29");
        assert!(
            aurora29.diagnostics.is_empty(),
            "{:?}",
            aurora29.diagnostics
        );
        assert!(aurora29.release_eligible());
        assert!(aurora29.positive_eligible());
        assert!(sample(&aurora29).guard_complete);
        assert_eq!(aurora29.guard_thresholds(), Some((100_000, 90_000)));
        assert_eq!(sample(&aurora29).lease_s, Some(120));

        fx.put(fx.params.join("fan_guard_c"), "95\n");
        assert!(!aurora29.positive_eligible());
        assert!(aurora29.release_eligible());
    }

    #[test]
    fn unsupported_release_keeps_telemetry_but_blocks_both_write_paths() {
        let fx = Fixture::new();
        let original = fx.discover();
        fx.put("kernel/osrelease", "7.4.0-aurora28\n");
        assert!(original.validate_identity().is_err());
        let hw = fx.discover();
        assert!(!hw.positive_eligible());
        assert!(!hw.release_eligible());
        assert!(sample(&hw).guard_complete);
    }

    #[test]
    fn wrong_cpu_binding_and_absent_guard_key_do_not_block_handoff() {
        let fx = Fixture::new();
        let original = fx.discover();
        let binding = fx.zone.join("cdev13");
        fs::remove_file(&binding).unwrap();
        symlink(fx.root.join("class/thermal/cooling_device5"), &binding).unwrap();
        assert!(!original.positive_eligible());
        let hw = fx.discover();
        assert!(!hw.positive_eligible());
        assert!(hw.release_eligible());
        assert!(
            hw.diagnostics
                .iter()
                .any(|d| d.contains("wrong fan cooling device binding"))
        );

        fs::remove_file(&binding).unwrap();
        symlink("../cooling_device19", binding).unwrap();
        fs::remove_file(fx.hwmon.join("temp207_label")).unwrap();
        let hw = fx.discover();
        assert!(!hw.positive_eligible());
        assert!(hw.release_eligible());
        assert!(!sample(&hw).guard_complete);
        assert!(
            hw.diagnostics
                .iter()
                .any(|d| d.contains("missing guard key TVDc"))
        );
    }

    #[test]
    fn samples_live_faults_without_treating_partial_data_as_complete() {
        let fx = Fixture::new();
        let hw = fx.discover();
        fx.put(fx.params.join("fan_lease_s"), "0\n");
        fx.put(fx.profile.join("profile"), "performance\n");
        fx.put(fx.hwmon.join("fan2_input"), "-1\n");
        fx.put(fx.sensor("TVDG"), "150001\n");
        fx.put(fx.hwmon.join("temp8_label"), "TCMb\n");
        let snapshot = sample(&hw);
        assert_eq!(snapshot.lease_s, Some(10));
        assert!(matches!(snapshot.profile, Some(PowerProfile::Performance)));
        assert_eq!(snapshot.fans[1].actual, None);
        assert_eq!(snapshot.fans[1].target, Some(0));
        assert_eq!(snapshot.t_cmb, None);
        assert!(snapshot.hottest.is_some());
        assert!(!snapshot.guard_complete);
        assert!(
            snapshot
                .diagnostics
                .iter()
                .any(|d| d.contains("duplicate guard key TCMb"))
        );
        assert!(
            snapshot
                .diagnostics
                .iter()
                .any(|d| d.contains("outside sensor range"))
        );
        assert!(!hw.positive_eligible());
        assert!(hw.release_eligible());
        fx.put(fx.params.join("fan_lease_s"), "4000\n");
        assert_eq!(sample(&hw).lease_s, Some(3600));
    }

    #[test]
    fn missing_guard_input_and_changed_guard_configuration_block_positive_requests() {
        let fx = Fixture::new();
        let hw = fx.discover();
        let input = fx.sensor("TVD0");
        fs::remove_file(&input).unwrap();
        assert!(!hw.positive_eligible());
        assert!(!sample(&hw).guard_complete);
        assert!(hw.release_eligible());
        fx.put(input, "53000\n");
        assert!(hw.positive_eligible());

        fx.put(fx.params.join("fan_guard_c"), "95\n");
        assert!(!hw.positive_eligible());
        assert!(hw.release_eligible());
    }

    #[test]
    fn detects_replaced_controller_even_with_same_canonical_path_and_name() {
        let fx = Fixture::new();
        let hw = fx.discover();
        fs::rename(&fx.hwmon, fx.hwmon.with_file_name("old")).unwrap();
        fx.put(fx.hwmon.join("name"), "macsmc_hwmon\n");
        assert!(hw.validate_identity().is_err());
        assert!(!hw.release_eligible());
        assert_eq!(sample(&hw).fans[0].target, None);
    }

    #[test]
    fn target_probe_does_not_follow_symlinks_or_disable_other_channel() {
        let fx = Fixture::new();
        let hw = fx.discover();
        assert!(hw.target_writable(1).unwrap());
        let target = fx.hwmon.join("fan2_target");
        fs::remove_file(&target).unwrap();
        assert_eq!(
            hw.target_writable(2).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        symlink("fan1_target", &target).unwrap();
        assert_eq!(
            hw.target_writable(2).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert!(hw.target_writable(1).unwrap());
        assert!(hw.release_eligible());
        assert_eq!(
            fs::read_to_string(fx.hwmon.join("fan1_target")).unwrap(),
            "0\n"
        );
    }
}
