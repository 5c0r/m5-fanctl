use std::fmt;

use serde::{Deserialize, Serialize};

use crate::hardware::Fan;
use crate::profiles::Profile;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PowerProfile {
    LowPower,
    Balanced,
    Performance,
}

impl PowerProfile {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "low-power" => Some(Self::LowPower),
            "balanced" => Some(Self::Balanced),
            "performance" => Some(Self::Performance),
            _ => None,
        }
    }
}

impl fmt::Display for PowerProfile {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::LowPower => "low-power",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        })
    }
}

pub fn thermal_permille(temp_mc: i32, state: u8, profile: PowerProfile, limit_mc: i32) -> u16 {
    let base = u16::from(state.min(10)) * 100;
    let lead = match profile {
        PowerProfile::LowPower => 4000i64,
        PowerProfile::Balanced => 10000,
        PowerProfile::Performance => return base,
    };
    let into_band = (i64::from(temp_mc) - (i64::from(limit_mc) - lead)).clamp(0, lead);
    base.min((into_band * 1000 / lead) as u16)
}

pub fn rpm_for(fan: &Fan, permille: u16) -> Option<u32> {
    let (min, max) = fan.min.zip(fan.max)?;
    if permille == 0 || min == 0 || max <= min {
        return None;
    }
    Some(min + (u64::from(max - min) * u64::from(permille.min(1000)) / 1000) as u32)
}

/// Evaluate a validated rule at the hottest raw guard temperature in m°C.
/// `hot` carries the application's previous override latch, not the kernel guard.
pub fn targets_for(
    profile: &Profile,
    temp_mc: i32,
    fans: &[Fan; 2],
    hot: bool,
) -> (Option<[u32; 2]>, bool) {
    match profile {
        Profile::Auto => (None, false),
        _ if temp_mc >= 80_000 || (hot && temp_mc >= 75_000) => {
            (fans[0].max.zip(fans[1].max).map(|(a, b)| [a, b]), true)
        }
        Profile::Fixed { rpm } => (Some(*rpm), false),
        Profile::Curve { points } => (curve_targets(points, temp_mc), false),
    }
}

fn curve_targets(points: &[[u32; 3]], temp_mc: i32) -> Option<[u32; 2]> {
    let &[first_temp, _, _] = points.first()?;
    if temp_mc < first_temp as i32 * 1000 {
        return None;
    }
    for pair in points.windows(2) {
        let [lo, lo1, lo2] = pair[0];
        let [hi, hi1, hi2] = pair[1];
        if temp_mc < hi as i32 * 1000 {
            let elapsed = (temp_mc - lo as i32 * 1000) as u64;
            let span = u64::from(hi - lo) * 1000;
            let rpm = |start, end| start + (u64::from(end - start) * elapsed / span) as u32;
            return Some([rpm(lo1, hi1), rpm(lo2, hi2)]);
        }
    }
    let &[_, rpm1, rpm2] = points.last()?;
    Some([rpm1, rpm2])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::{EXAMPLE, Profiles, Scope, fixture_fans};

    #[test]
    fn curve_releases_below_first_knot_and_interpolates_each_fan_in_millicelsius() {
        let fans = fixture_fans();
        let profiles: Profiles = serde_json::from_str(EXAMPLE).unwrap();
        let rule = profiles.rule_for(PowerProfile::Balanced);
        for (temp, want) in [
            (54_999, None),
            (55_000, Some([1500, 1500])),
            (60_000, Some([1850, 1950])),
            (60_099, Some([1856, 1958])),
            (65_000, Some([2200, 2400])),
            (79_999, Some([3800, 4100])),
        ] {
            assert_eq!(
                targets_for(rule, temp, &fans, false),
                (want, false),
                "{temp}"
            );
        }
    }

    #[test]
    fn zero_degree_curve_requests_rpm_below_forty_without_changing_auto_handoff() {
        let fans = fixture_fans();
        let rule = Profile::Curve {
            points: vec![[0, 1500, 1700], [30, 1800, 2300], [60, 3000, 3500]],
        };
        rule.validate(&fans).unwrap();
        for (temp, wanted) in [
            (-1, None),
            (0, Some([1500, 1700])),
            (15_000, Some([1650, 2000])),
            (35_000, Some([2000, 2500])),
        ] {
            assert_eq!(targets_for(&rule, temp, &fans, false), (wanted, false));
        }
    }

    #[test]
    fn hot_latch_follows_non_auto_rules_and_auto_clears_it() {
        let fans = fixture_fans();
        let mut profiles: Profiles = serde_json::from_str(EXAMPLE).unwrap();
        let balanced = profiles.rule_for(PowerProfile::Balanced);
        let performance = profiles.rule_for(PowerProfile::Performance);
        let auto = profiles.rule_for(PowerProfile::LowPower);
        let max = (Some([5349, 5777]), true);
        assert_eq!(targets_for(balanced, 80_000, &fans, false), max);
        assert_eq!(targets_for(performance, 75_000, &fans, max.1), max);
        assert_eq!(
            targets_for(performance, 74_999, &fans, max.1),
            (Some([3000, 3200]), false)
        );
        assert_eq!(targets_for(auto, 80_000, &fans, max.1), (None, false));

        profiles.scope = Scope::OneForAll;
        let shared_balanced = profiles.rule_for(PowerProfile::Balanced);
        let shared_low_power = profiles.rule_for(PowerProfile::LowPower);
        assert_eq!(targets_for(shared_balanced, 80_000, &fans, false), max);
        assert_eq!(targets_for(shared_low_power, 76_000, &fans, max.1), max);
        assert_eq!(
            targets_for(shared_low_power, 74_999, &fans, max.1),
            (Some([2500, 2700]), false)
        );
    }
}
