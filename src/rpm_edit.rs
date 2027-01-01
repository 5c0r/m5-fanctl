//! Draft editing only. Applying a profile and thermal protection are separate policies.

use crate::profiles::Profile;

pub type FanBounds = [(u32, u32); 2];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LinkMode {
    #[default]
    Independent,
    Delta,
    SameRpm,
}

impl LinkMode {
    pub fn next(self) -> Self {
        match self {
            Self::Independent => Self::Delta,
            Self::Delta => Self::SameRpm,
            Self::SameRpm => Self::Independent,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Independent => "Independent",
            Self::Delta => "Same change",
            Self::SameRpm => "Same RPM",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpmUnit {
    Rpm,
    Percent,
}

impl RpmUnit {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rpm => "RPM",
            Self::Percent => "%",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RpmEdit {
    original: [u32; 2],
    range: (u32, u32),
    span: (u32, u32),
    fan: usize,
    mode: LinkMode,
}

impl RpmEdit {
    pub fn from_rule(
        rule: &Profile,
        knot: Option<usize>,
        bounds: FanBounds,
        fan: usize,
        mode: LinkMode,
    ) -> Result<Self, String> {
        check_bounds(bounds, fan)?;
        let mut allowed = bounds;
        let original = match (rule, knot) {
            (Profile::Fixed { rpm }, None) => *rpm,
            (Profile::Curve { points }, Some(index)) => {
                let &[_, a, b] = points.get(index).ok_or("Select a curve point first.")?;
                if let Some(previous) = index.checked_sub(1).and_then(|i| points.get(i)) {
                    for (i, range) in allowed.iter_mut().enumerate() {
                        range.0 = range.0.max(previous[i + 1]);
                    }
                }
                if let Some(next) = points.get(index + 1) {
                    for (i, range) in allowed.iter_mut().enumerate() {
                        range.1 = range.1.min(next[i + 1]);
                    }
                }
                [a, b]
            }
            _ => return Err("Select a fixed RPM or a curve point to edit.".into()),
        };
        let (lo, hi) = allowed[fan];
        let (other_lo, other_hi) = allowed[1 - fan];
        let range = match mode {
            LinkMode::Independent => (i64::from(lo), i64::from(hi)),
            LinkMode::Delta => {
                let offset = i64::from(original[fan]) - i64::from(original[1 - fan]);
                (
                    i64::from(lo).max(i64::from(other_lo) + offset),
                    i64::from(hi).min(i64::from(other_hi) + offset),
                )
            }
            LinkMode::SameRpm => (i64::from(lo.max(other_lo)), i64::from(hi.min(other_hi))),
        };
        if range.0 > range.1 {
            return Err("No legal RPM between the neighboring points and fan limits.".into());
        }
        let span = if mode == LinkMode::SameRpm {
            common_span(bounds)?
        } else {
            bounds[fan]
        };
        Ok(Self {
            original,
            range: (range.0 as u32, range.1 as u32),
            span,
            fan,
            mode,
        })
    }

    /// Allowed RPM for the currently selected fan or the equal pair, including neighbors.
    pub fn range(self) -> (u32, u32) {
        self.range
    }

    /// The hardware span against which numbers entered as percentages are interpreted.
    pub fn span(self) -> (u32, u32) {
        self.span
    }

    pub fn original(self) -> [u32; 2] {
        self.original
    }

    /// Pointer editing clamps, preserving exact endpoints even when not multiples of 50.
    pub fn preview(self, value: i64, snap: bool) -> [u32; 2] {
        let (lo, hi) = (i64::from(self.range.0), i64::from(self.range.1));
        let mut value = value.clamp(lo, hi);
        if snap && value > lo && value < hi {
            value = (((value + 25) / 50) * 50).clamp(lo, hi);
        }
        self.pair(value as u32)
    }

    /// Exact entry rejects a value outside the valid range instead of silently clamping it.
    pub fn from_text(self, text: &str, unit: RpmUnit) -> Result<[u32; 2], String> {
        let text = text.trim();
        let value = match unit {
            RpmUnit::Rpm => whole(text).ok_or("Enter a whole number in RPM.")?,
            RpmUnit::Percent => {
                let bp = percent_basis_points(text)
                    .filter(|&p| p <= 10_000)
                    .ok_or("Enter 0–100%, with at most two decimal places.")?;
                let (min, max) = self.span;
                min + ((u64::from(max - min) * u64::from(bp) + 5_000) / 10_000) as u32
            }
        };
        let (lo, hi) = self.range;
        if !(lo..=hi).contains(&value) {
            return Err(format!(
                "{value} RPM is outside the allowed {lo}–{hi} RPM for this edit."
            ));
        }
        Ok(self.pair(value))
    }

    fn pair(self, value: u32) -> [u32; 2] {
        let mut pair = self.original;
        pair[self.fan] = value;
        match self.mode {
            LinkMode::Independent => (),
            LinkMode::Delta => {
                let delta = i64::from(value) - i64::from(self.original[self.fan]);
                pair[1 - self.fan] = (i64::from(pair[1 - self.fan]) + delta) as u32;
            }
            LinkMode::SameRpm => pair[1 - self.fan] = value,
        }
        pair
    }
}

pub fn make_same_rpm(rule: &Profile, bounds: FanBounds, fan: usize) -> Result<Profile, String> {
    check_bounds(bounds, fan)?;
    let (lo, hi) = common_span(bounds)?;
    let equal = |value: u32| [value.clamp(lo, hi); 2];
    Ok(match rule {
        Profile::Auto => Profile::Auto,
        Profile::Fixed { rpm } => Profile::Fixed {
            rpm: equal(rpm[fan]),
        },
        Profile::Curve { points } => Profile::Curve {
            points: points
                .iter()
                .map(|point| {
                    let [a, b] = equal(point[fan + 1]);
                    [point[0], a, b]
                })
                .collect(),
        },
    })
}

pub fn is_same_rpm(rule: &Profile) -> bool {
    match rule {
        Profile::Auto => true,
        Profile::Fixed { rpm: [a, b] } => a == b,
        Profile::Curve { points } => points.iter().all(|[_, a, b]| a == b),
    }
}

fn check_bounds(bounds: FanBounds, fan: usize) -> Result<(), String> {
    if fan >= bounds.len() || !bounds.iter().all(|&(min, max)| 0 < min && min < max) {
        Err("Both fan RPM ranges must be known.".into())
    } else {
        Ok(())
    }
}

fn common_span([(min_a, max_a), (min_b, max_b)]: FanBounds) -> Result<(u32, u32), String> {
    let range = (min_a.max(min_b), max_a.min(max_b));
    (range.0 <= range.1)
        .then_some(range)
        .ok_or_else(|| "The two fan RPM ranges do not overlap.".into())
}

fn whole(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        None
    } else {
        s.parse().ok()
    }
}

fn percent_basis_points(s: &str) -> Option<u32> {
    let s = s.strip_suffix('%').unwrap_or(s).trim();
    let (integer, decimals) = s.split_once('.').unwrap_or((s, ""));
    if (integer.is_empty() && decimals.is_empty()) || decimals.len() > 2 {
        return None;
    }
    let integer = if integer.is_empty() {
        0
    } else {
        whole(integer)?
    };
    let decimals = match decimals.len() {
        0 => 0,
        1 => whole(decimals)? * 10,
        _ => whole(decimals)?,
    };
    integer.checked_mul(100)?.checked_add(decimals)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOUNDS: FanBounds = [(1350, 5349), (1350, 5777)];

    #[test]
    fn same_rpm_normalizes_only_the_draft_and_caps_to_the_common_span() {
        let old = Profile::Curve {
            points: vec![[20, 2000, 2500], [60, 3900, 5600]],
        };
        let updated = make_same_rpm(&old, BOUNDS, 1).unwrap();
        assert_eq!(
            updated,
            Profile::Curve {
                points: vec![[20, 2500, 2500], [60, 5349, 5349]]
            }
        );
        assert!(is_same_rpm(&updated) && !is_same_rpm(&old));
        assert!(make_same_rpm(&old, [(1000, 2000), (2100, 4000)], 0).is_err());
    }

    #[test]
    fn matching_draft_speeds_do_not_change_either_fans_hot_guard_limit() {
        let fans = crate::profiles::fixture_fans();
        let rule = Profile::Fixed { rpm: [2557, 2557] };
        assert_eq!(
            crate::policy::targets_for(&rule, 35_000, &fans, false),
            (Some([2557, 2557]), false)
        );
        assert_eq!(
            crate::policy::targets_for(&rule, 80_000, &fans, false),
            (Some([5349, 5777]), true)
        );
        assert_eq!(
            crate::policy::targets_for(&rule, 74_999, &fans, true),
            (Some([2557, 2557]), false)
        );
    }

    #[test]
    fn exact_rpm_and_percent_use_distinct_spans_and_never_request_zero() {
        let profile = Profile::Fixed { rpm: [2000, 2000] };
        let same = RpmEdit::from_rule(&profile, None, BOUNDS, 1, LinkMode::SameRpm).unwrap();
        assert_eq!(same.range(), (1350, 5349));
        assert_eq!(same.from_text("2557", RpmUnit::Rpm).unwrap(), [2557, 2557]);
        assert_eq!(same.from_text("0%", RpmUnit::Percent).unwrap(), [1350; 2]);
        assert_eq!(same.from_text("50", RpmUnit::Percent).unwrap(), [3350; 2]);
        assert_eq!(
            same.from_text("100.00%", RpmUnit::Percent).unwrap(),
            [5349; 2]
        );
        assert!(same.from_text("5777", RpmUnit::Rpm).is_err());
        assert!(same.from_text("0", RpmUnit::Rpm).is_err());
        for invalid in ["100.01", "19.001", "NaN", "-1", ".", "1e1", "4294967295"] {
            assert!(
                same.from_text(invalid, RpmUnit::Percent).is_err(),
                "{invalid}"
            );
        }
        assert!(same.from_text("2500.5", RpmUnit::Rpm).is_err());
        let independent =
            RpmEdit::from_rule(&profile, None, BOUNDS, 1, LinkMode::Independent).unwrap();
        assert_eq!(
            independent.from_text("50.5", RpmUnit::Percent).unwrap(),
            [2000, 3586]
        );
        assert_eq!(
            independent.from_text("100%", RpmUnit::Percent).unwrap(),
            [2000, 5777]
        );
    }

    #[test]
    fn delta_and_equal_drag_respect_both_neighboring_curves() {
        let rule = Profile::Curve {
            points: vec![[30, 1500, 1800], [50, 2000, 2200], [60, 3005, 3500]],
        };
        let delta = RpmEdit::from_rule(&rule, Some(1), BOUNDS, 0, LinkMode::Delta).unwrap();
        assert_eq!(delta.range(), (1600, 3005));
        assert_eq!(delta.from_text("2503", RpmUnit::Rpm).unwrap(), [2503, 2703]);
        assert_eq!(delta.preview(10_000, true), [3005, 3205]);
        assert!(delta.from_text("1500", RpmUnit::Rpm).is_err());
        let same = RpmEdit::from_rule(&rule, Some(1), BOUNDS, 1, LinkMode::SameRpm).unwrap();
        assert_eq!(same.range(), (1800, 3005));
        assert_eq!(same.preview(2491, true), [2500; 2]);
        assert_eq!(same.preview(9999, true), [3005; 2]);
        assert!(same.from_text("0%", RpmUnit::Percent).is_err());
    }
}
