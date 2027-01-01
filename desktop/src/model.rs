use std::collections::VecDeque;
use std::time::{Duration, Instant};

use m5_fanctl::hardware::{Fan, FanReading, Snapshot};
use m5_fanctl::policy::PowerProfile;
use m5_fanctl::profiles::{Profile, Profiles, Scope};
use m5_fanctl::rpm_edit::{LinkMode, RpmEdit, RpmUnit, is_same_rpm, make_same_rpm};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Version {
    pub bus: String,
    pub owner: String,
    pub revision: u64,
}

pub const POWER_PROFILES: [PowerProfile; 3] = [
    PowerProfile::LowPower,
    PowerProfile::Balanced,
    PowerProfile::Performance,
];

#[derive(Clone, Copy)]
pub enum Mode {
    Auto,
    Fixed,
    Curve,
}

#[derive(Default)]
pub struct Draft {
    base: Option<(Version, Profiles)>,
    pub rules: Profiles,
    undo: [VecDeque<Profile>; 4],
    links: [LinkMode; 4],
    pub edit_profile: Option<PowerProfile>,
    pub knot: usize,
    pub fan: usize,
}

pub struct NumericEdit {
    version: Version,
    slot: usize,
    knot: Option<usize>,
    fan: usize,
    limits: Limits,
    link: LinkMode,
    pub rpm: RpmEdit,
}

impl Draft {
    pub fn ready(&self) -> bool {
        self.base.is_some()
    }

    pub fn dirty(&self) -> bool {
        self.base
            .as_ref()
            .is_some_and(|(_, saved)| *saved != self.rules)
    }

    pub fn matches_remote(&self, version: &Version, profiles: &Profiles) -> bool {
        self.base
            .as_ref()
            .is_some_and(|(v, rules)| v == version && rules == profiles)
    }

    /// Returns true only when the editor was replaced by a new remote baseline.
    pub fn observe(&mut self, version: &Version, profiles: &Profiles) -> bool {
        if self.dirty() || self.matches_remote(version, profiles) {
            return false;
        }
        self.reload(version.clone(), profiles.clone());
        true
    }

    pub fn reload(&mut self, version: Version, profiles: Profiles) {
        self.rules = profiles.clone();
        self.base = Some((version, profiles));
        self.undo.iter_mut().for_each(VecDeque::clear);
        for slot in 0..self.links.len() {
            self.check_link(slot);
        }
        self.knot = 0;
    }

    pub fn saved(&mut self, version: Version) {
        self.base = Some((version, self.rules.clone()));
    }

    pub fn active_profile(&self, observed: Option<PowerProfile>) -> PowerProfile {
        self.edit_profile
            .or(observed)
            .unwrap_or(PowerProfile::Balanced)
    }

    fn slot(&self, profile: PowerProfile) -> usize {
        match (self.rules.scope, profile) {
            (Scope::OneForAll, _) => 0,
            (Scope::ByProfile, PowerProfile::LowPower) => 1,
            (Scope::ByProfile, PowerProfile::Balanced) => 2,
            (Scope::ByProfile, PowerProfile::Performance) => 3,
        }
    }

    fn rule_mut(&mut self, slot: usize) -> &mut Profile {
        match slot {
            0 => &mut self.rules.shared,
            1 => &mut self.rules.low_power,
            2 => &mut self.rules.balanced,
            _ => &mut self.rules.performance,
        }
    }

    pub fn link(&self, profile: PowerProfile) -> LinkMode {
        self.links[self.slot(profile)]
    }

    pub fn set_link(
        &mut self,
        profile: PowerProfile,
        mode: LinkMode,
        limits: Limits,
    ) -> Result<(), String> {
        if mode == LinkMode::SameRpm {
            let next = make_same_rpm(self.rules.rule_for(profile), limits.0, self.fan)?;
            self.replace_rule(profile, next);
        }
        let slot = self.slot(profile);
        self.links[slot] = mode;
        Ok(())
    }

    fn check_link(&mut self, slot: usize) {
        if self.links[slot] == LinkMode::SameRpm && !is_same_rpm(self.rule_mut(slot)) {
            self.links[slot] = LinkMode::Independent;
        }
    }

    fn rpm_knot(&self, profile: PowerProfile) -> Option<usize> {
        match self.rules.rule_for(profile) {
            Profile::Curve { points } => Some(self.knot.min(points.len().saturating_sub(1))),
            _ => None,
        }
    }

    pub fn rpm_edit(
        &self,
        profile: PowerProfile,
        knot: Option<usize>,
        fan: usize,
        limits: Limits,
    ) -> Result<RpmEdit, String> {
        RpmEdit::from_rule(
            self.rules.rule_for(profile),
            knot,
            limits.0,
            fan,
            self.link(profile),
        )
    }

    pub fn step_rpm(
        &mut self,
        profile: PowerProfile,
        fan: usize,
        delta: i32,
        limits: Limits,
    ) -> Result<(), String> {
        let knot = self.rpm_knot(profile);
        let edit = self.rpm_edit(profile, knot, fan, limits)?;
        let rpm = edit.preview(i64::from(edit.original()[fan]) + i64::from(delta), false);
        self.fan = fan;
        self.replace_rpm(profile, knot, rpm);
        Ok(())
    }

    pub fn begin_numeric(
        &mut self,
        profile: PowerProfile,
        fan: usize,
        limits: Limits,
        version: &Version,
        saved: &Profiles,
    ) -> Result<NumericEdit, String> {
        if !self.matches_remote(version, saved) {
            return Err("Saved settings changed. Reload before editing an exact value.".into());
        }
        let knot = self.rpm_knot(profile);
        let rpm = self.rpm_edit(profile, knot, fan, limits)?;
        self.fan = fan;
        self.knot = knot.unwrap_or(0);
        Ok(NumericEdit {
            version: version.clone(),
            slot: self.slot(profile),
            knot,
            fan,
            limits,
            link: self.link(profile),
            rpm,
        })
    }

    pub fn commit_numeric(
        &mut self,
        edit: &NumericEdit,
        profile: PowerProfile,
        limits: Limits,
        (version, saved): (&Version, &Profiles),
        (text, unit): (&str, RpmUnit),
    ) -> Result<(), String> {
        if edit.version != *version || !self.matches_remote(version, saved) {
            return Err("The service or saved settings changed. No value was edited.".into());
        }
        let knot = self.rpm_knot(profile);
        if self.slot(profile) != edit.slot
            || knot != edit.knot
            || self.fan != edit.fan
            || limits != edit.limits
            || self.link(profile) != edit.link
        {
            return Err("The editing target changed. No value was edited.".into());
        }
        let current = self.rpm_edit(profile, knot, edit.fan, limits)?;
        if current.original() != edit.rpm.original() || current.range() != edit.rpm.range() {
            return Err("The draft changed. No value was edited.".into());
        }
        self.replace_rpm(profile, knot, current.from_text(text, unit)?);
        Ok(())
    }

    fn replace_rpm(&mut self, profile: PowerProfile, knot: Option<usize>, rpm: [u32; 2]) {
        match (self.rules.rule_for(profile), knot) {
            (Profile::Fixed { .. }, None) => self.replace_rule(profile, Profile::Fixed { rpm }),
            (Profile::Curve { points }, Some(i)) => {
                let mut points = points.clone();
                points[i][1..].copy_from_slice(&rpm);
                self.replace_rule(profile, Profile::Curve { points });
            }
            _ => {}
        }
    }

    pub fn replace_rule(&mut self, profile: PowerProfile, next: Profile) {
        let slot = self.slot(profile);
        let rule = self.rule_mut(slot);
        if *rule == next {
            return;
        }
        let old = std::mem::replace(rule, next);
        let undo = &mut self.undo[slot];
        if undo.len() == 32 {
            undo.pop_front();
        }
        undo.push_back(old);
        self.check_link(slot);
        self.clamp_selection(profile);
    }

    pub fn select_scope(&mut self, scope: Scope) {
        self.rules.scope = scope;
        self.knot = 0;
    }

    pub fn select_profile(&mut self, profile: PowerProfile) {
        self.edit_profile = Some(profile);
        self.knot = 0;
    }

    pub fn clamp_selection(&mut self, profile: PowerProfile) {
        self.knot = match self.rules.rule_for(profile) {
            Profile::Curve { points } => self.knot.min(points.len().saturating_sub(1)),
            _ => 0,
        };
    }

    pub fn can_undo(&self, profile: PowerProfile) -> bool {
        !self.undo[self.slot(profile)].is_empty()
    }

    pub fn undo(&mut self, profile: PowerProfile) {
        let slot = self.slot(profile);
        if let Some(old) = self.undo[slot].pop_back() {
            *self.rule_mut(slot) = old;
            self.check_link(slot);
            self.clamp_selection(profile);
        }
    }

    pub fn set_mode(
        &mut self,
        profile: PowerProfile,
        mode: Mode,
        limits: Limits,
    ) -> Result<(), String> {
        let next = match (mode, self.rules.rule_for(profile)) {
            (Mode::Auto, _) => Profile::Auto,
            (Mode::Fixed, Profile::Fixed { .. }) | (Mode::Curve, Profile::Curve { .. }) => {
                return Ok(());
            }
            (Mode::Fixed, _) => Profile::Fixed {
                rpm: [limits.0[0].0, limits.0[1].0],
            },
            (Mode::Curve, _) => Profile::Curve {
                points: [(55, 10), (65, 30), (70, 45), (75, 60)]
                    .map(|(temp, percent)| {
                        [
                            temp,
                            limits.at_percent(0, percent),
                            limits.at_percent(1, percent),
                        ]
                    })
                    .to_vec(),
            },
        };
        let next = if !matches!(mode, Mode::Auto) && self.link(profile) == LinkMode::SameRpm {
            make_same_rpm(&next, limits.0, self.fan)?
        } else {
            next
        };
        self.replace_rule(profile, next);
        Ok(())
    }

    pub fn add(&mut self, profile: PowerProfile) -> Result<(), &'static str> {
        let Profile::Curve { points } = self.rules.rule_for(profile) else {
            return Ok(());
        };
        if points.len() >= 8 {
            return Err("A curve can have at most eight knots.");
        }
        let selected = self.knot.min(points.len() - 1);
        let [temp, a, b] = points[selected];
        let (insert, knot) = match points.get(selected + 1) {
            Some(&[next, c, d]) if next > temp + 1 => (
                selected + 1,
                [temp.midpoint(next), a.midpoint(c), b.midpoint(d)],
            ),
            None if temp < 79 => (selected + 1, [temp + 1, a, b]),
            _ => return Err("No free degree after this knot; select another segment."),
        };
        let mut points = points.clone();
        points.insert(insert, knot);
        self.replace_rule(profile, Profile::Curve { points });
        self.knot = insert;
        Ok(())
    }

    pub fn delete(&mut self, profile: PowerProfile) -> Result<(), &'static str> {
        let Profile::Curve { points } = self.rules.rule_for(profile) else {
            return Ok(());
        };
        if points.len() <= 2 {
            return Err("A curve needs at least two knots.");
        }
        let mut points = points.clone();
        points.remove(self.knot.min(points.len() - 1));
        self.replace_rule(profile, Profile::Curve { points });
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Limits(pub [(u32, u32); 2]);

impl Limits {
    pub fn from_fans(fans: &[Fan; 2]) -> Option<Self> {
        let pairs = [fans[0].min.zip(fans[0].max)?, fans[1].min.zip(fans[1].max)?];
        (fans[0].index == 1
            && fans[1].index == 2
            && pairs.iter().all(|&(min, max)| min > 0 && min < max))
        .then_some(Self(pairs))
    }

    fn at_percent(self, fan: usize, percent: u64) -> u32 {
        let (min, max) = self.0[fan];
        min + (u64::from(max - min) * percent / 100) as u32
    }

    pub fn at_fraction(self, fan: usize, fraction: f32) -> u32 {
        let (min, max) = self.0[fan];
        min + ((max - min) as f32 * fraction.clamp(0., 1.)).round() as u32
    }

    pub fn fraction(self, fan: usize, rpm: u32) -> f32 {
        let (min, max) = self.0[fan];
        (rpm.clamp(min, max) - min) as f32 / (max - min) as f32
    }
}

pub fn clamp_temp(points: &[[u32; 3]], index: usize, temp: u32) -> u32 {
    temp.clamp(
        index.checked_sub(1).map_or(0, |i| points[i][0] + 1),
        points.get(index + 1).map_or(79, |p| p[0] - 1),
    )
}

pub const HISTORY_SECONDS: u64 = 600;
pub const MAX_SAMPLE_GAP: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
pub struct Sample {
    pub time: Instant,
    pub profile: Option<PowerProfile>,
    pub temperature: [Option<f32>; 2],
    pub actual: [Option<u32>; 2],
    pub target: [Option<u32>; 2],
    pub starts_segment: bool,
}

pub fn fan_sample<'a>(snapshot: &'a Snapshot, fans: &[Fan], index: u8) -> Option<&'a FanReading> {
    let position = fans.iter().position(|fan| fan.index == index)?;
    snapshot.fans.get(position)
}

impl Sample {
    pub fn read(snapshot: &Snapshot, fans: &[Fan], time: Instant, starts_segment: bool) -> Self {
        let readings = [1, 2].map(|index| fan_sample(snapshot, fans, index));
        Self {
            time,
            profile: snapshot.profile,
            temperature: [snapshot.hottest.as_ref().map(|(_, t)| *t), snapshot.t_cmb]
                .map(|t| t.map(|t| t as f32 / 1000.)),
            actual: readings.map(|r| r.and_then(|fan| fan.actual)),
            target: readings.map(|r| r.and_then(|fan| fan.target)),
            starts_segment,
        }
    }

    pub fn has_values(&self) -> bool {
        self.temperature.iter().any(Option::is_some)
            || self.actual.iter().chain(&self.target).any(Option::is_some)
    }
}

#[derive(Default)]
pub struct History(VecDeque<Sample>);

impl History {
    pub fn push(&mut self, sample: Sample) {
        self.prune(sample.time);
        if self.0.len() == HISTORY_SECONDS as usize + 1 {
            self.0.pop_front();
        }
        self.0.push_back(sample);
    }

    pub fn prune(&mut self, now: Instant) {
        while self
            .0
            .front()
            .is_some_and(|s| now.duration_since(s.time).as_secs() > HISTORY_SECONDS)
        {
            self.0.pop_front();
        }
    }

    pub fn window(&self, now: Instant, seconds: u64) -> impl Iterator<Item = &Sample> {
        self.0
            .iter()
            .filter(move |s| now.duration_since(s.time) <= Duration::from_secs(seconds))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: Limits = Limits([(1350, 5349), (1350, 5777)]);

    fn version(revision: u64) -> Version {
        Version {
            bus: "bus".into(),
            owner: ":1.1".into(),
            revision,
        }
    }

    #[test]
    fn remote_revision_and_service_restart_never_replace_dirty_draft() {
        let mut draft = Draft::default();
        let saved = Profiles::default();
        assert!(draft.observe(&version(1), &saved));
        draft
            .set_mode(PowerProfile::Balanced, Mode::Curve, LIMITS)
            .unwrap();
        let edited = draft.rules.clone();
        assert!(!draft.observe(&version(2), &saved));
        assert!(!draft.matches_remote(&version(2), &saved));
        let replacement = Version {
            owner: ":1.2".into(),
            ..version(1)
        };
        assert!(!draft.observe(&replacement, &saved));
        assert!(!draft.matches_remote(&replacement, &saved));
        assert_eq!(draft.rules, edited);
        draft.reload(replacement.clone(), saved.clone());
        assert!(!draft.dirty());
        assert!(draft.matches_remote(&replacement, &saved));
    }

    #[test]
    fn curve_edits_clamp_against_neighbours_without_moving_other_fan() {
        let mut draft = Draft::default();
        let profile = PowerProfile::Balanced;
        draft.set_mode(profile, Mode::Curve, LIMITS).unwrap();
        let Profile::Curve { points } = &draft.rules.shared else {
            panic!("expected a curve")
        };
        assert_eq!(
            points.iter().map(|k| k[0]).collect::<Vec<_>>(),
            [55, 65, 70, 75]
        );
        let middle = draft.rpm_edit(profile, Some(1), 0, LIMITS).unwrap();
        assert_eq!(clamp_temp(points, 1, 100), 69);
        assert_eq!(middle.preview(i64::MAX, true), [points[2][1], points[1][2]]);
        let last = draft.rpm_edit(profile, Some(3), 1, LIMITS).unwrap();
        assert_eq!(clamp_temp(points, 3, 100), 79);
        assert_eq!(last.preview(i64::MAX, true), [points[3][1], 5777]);
    }

    #[test]
    fn add_delete_and_undo_affect_only_selected_rule() {
        let mut draft = Draft::default();
        let profile = PowerProfile::Performance;
        draft.set_mode(profile, Mode::Fixed, LIMITS).unwrap();
        draft.select_scope(Scope::ByProfile);
        draft.set_mode(profile, Mode::Curve, LIMITS).unwrap();
        let original = draft.rules.performance.clone();
        draft.add(profile).unwrap();
        assert_eq!(draft.knot, 1);
        let Profile::Curve { points } = &draft.rules.performance else {
            panic!("expected a curve")
        };
        assert_eq!(points[1][0], 60);
        draft.delete(profile).unwrap();
        assert_eq!(draft.rules.performance, original);
        draft.undo(profile);
        assert_ne!(draft.rules.performance, original);
        assert_eq!(draft.rules.balanced, Profile::Auto);
        assert_eq!(draft.rules.shared, Profile::Fixed { rpm: [1350, 1350] });
    }

    #[test]
    fn same_rpm_normalizes_once_from_the_selected_fan_and_undo_resets_the_mode() {
        let profile = PowerProfile::Balanced;
        let saved = Profiles {
            shared: Profile::Fixed { rpm: [2400, 5677] },
            ..Profiles::default()
        };
        let mut draft = Draft::default();
        draft.reload(version(1), saved.clone());
        draft.fan = 1;

        draft.set_link(profile, LinkMode::SameRpm, LIMITS).unwrap();
        assert_eq!(draft.rules.shared, Profile::Fixed { rpm: [5349, 5349] });
        assert_eq!(draft.link(profile), LinkMode::SameRpm);
        draft.select_scope(Scope::ByProfile);
        assert_eq!(draft.link(profile), LinkMode::Independent);
        draft.set_link(profile, LinkMode::Delta, LIMITS).unwrap();
        assert_eq!(draft.link(PowerProfile::Performance), LinkMode::Independent);
        draft.select_scope(Scope::OneForAll);
        assert_eq!(draft.link(profile), LinkMode::SameRpm);
        draft.undo(profile);
        assert_eq!(draft.rules, saved);
        assert_eq!(draft.link(profile), LinkMode::Independent);
        assert!(!draft.can_undo(profile));
        draft.select_scope(Scope::ByProfile);
        assert_eq!(draft.link(profile), LinkMode::Delta);
    }

    #[test]
    fn same_rpm_seeds_and_knot_insertions_remain_equal_with_unequal_fan_bounds() {
        let profile = PowerProfile::Balanced;
        let limits = Limits([(1350, 5349), (1500, 5777)]);
        let mut draft = Draft::default();
        draft.set_link(profile, LinkMode::SameRpm, limits).unwrap();
        draft.set_mode(profile, Mode::Fixed, limits).unwrap();
        assert_eq!(draft.rules.shared, Profile::Fixed { rpm: [1500, 1500] });
        draft.set_mode(profile, Mode::Curve, limits).unwrap();
        draft.add(profile).unwrap();
        assert!(is_same_rpm(&draft.rules.shared));
        assert_eq!(draft.link(profile), LinkMode::SameRpm);
    }

    #[test]
    fn fixed_percent_uses_selected_fan_span_and_preserves_a_same_change_offset() {
        let mut draft = Draft::default();
        let profile = PowerProfile::Balanced;
        let saved = Profiles {
            shared: Profile::Fixed { rpm: [2000, 2500] },
            ..Profiles::default()
        };
        let version = version(1);
        draft.reload(version.clone(), saved.clone());
        draft.set_link(profile, LinkMode::Delta, LIMITS).unwrap();
        let edit = draft
            .begin_numeric(profile, 1, LIMITS, &version, &saved)
            .unwrap();
        draft
            .commit_numeric(
                &edit,
                profile,
                LIMITS,
                (&version, &saved),
                ("50", RpmUnit::Percent),
            )
            .unwrap();
        assert_eq!(draft.rules.shared, Profile::Fixed { rpm: [3064, 3564] });
        draft.step_rpm(profile, 0, 100, LIMITS).unwrap();
        assert_eq!(draft.rules.shared, Profile::Fixed { rpm: [3164, 3664] });
        draft.undo(profile);
        draft.undo(profile);
        assert_eq!(draft.rules, saved);
        assert_eq!(draft.link(profile), LinkMode::Delta);
    }

    #[test]
    fn curve_typed_edits_use_common_span_and_reject_rpm_outside_the_neighbor_range() {
        let mut draft = Draft::default();
        let profile = PowerProfile::Balanced;
        let saved = Profiles {
            shared: Profile::Curve {
                points: vec![[55, 1800, 1800], [65, 2600, 2600], [75, 3800, 3800]],
            },
            ..Profiles::default()
        };
        let version = version(1);
        draft.reload(version.clone(), saved.clone());
        draft.set_link(profile, LinkMode::SameRpm, LIMITS).unwrap();
        draft.knot = 1;
        let edit = draft
            .begin_numeric(profile, 1, LIMITS, &version, &saved)
            .unwrap();
        assert!(
            draft
                .commit_numeric(
                    &edit,
                    profile,
                    LIMITS,
                    (&version, &saved),
                    ("1799", RpmUnit::Rpm)
                )
                .is_err()
        );
        assert_eq!(draft.rules, saved);
        assert!(!draft.can_undo(profile));
        draft
            .commit_numeric(
                &edit,
                profile,
                LIMITS,
                (&version, &saved),
                ("2603", RpmUnit::Rpm),
            )
            .unwrap();
        draft.knot = 2;
        let edit = draft
            .begin_numeric(profile, 1, LIMITS, &version, &saved)
            .unwrap();
        draft
            .commit_numeric(
                &edit,
                profile,
                LIMITS,
                (&version, &saved),
                ("100", RpmUnit::Percent),
            )
            .unwrap();
        assert_eq!(
            draft.rules.shared,
            Profile::Curve {
                points: vec![[55, 1800, 1800], [65, 2603, 2603], [75, 5349, 5349]],
            }
        );
    }

    #[test]
    fn an_open_numeric_edit_cannot_overwrite_a_new_revision_or_service_owner() {
        let mut draft = Draft::default();
        let profile = PowerProfile::Balanced;
        let saved = Profiles {
            shared: Profile::Fixed { rpm: [2000, 2500] },
            ..Profiles::default()
        };
        let v1 = version(1);
        draft.reload(v1.clone(), saved.clone());
        let edit = draft
            .begin_numeric(profile, 0, LIMITS, &v1, &saved)
            .unwrap();
        let v2 = version(2);
        assert!(draft.observe(&v2, &saved));
        assert!(
            draft
                .commit_numeric(
                    &edit,
                    profile,
                    LIMITS,
                    (&v2, &saved),
                    ("2900", RpmUnit::Rpm)
                )
                .is_err()
        );
        let edit = draft
            .begin_numeric(profile, 0, LIMITS, &v2, &saved)
            .unwrap();
        let restarted = Version {
            owner: ":1.2".into(),
            ..v2
        };
        assert!(draft.observe(&restarted, &saved));
        assert!(
            draft
                .commit_numeric(
                    &edit,
                    profile,
                    LIMITS,
                    (&restarted, &saved),
                    ("2900", RpmUnit::Rpm),
                )
                .is_err()
        );
        assert_eq!(draft.rules, saved);
        assert!(!draft.can_undo(profile));
    }

    #[test]
    fn history_expires_old_samples_and_never_exceeds_capacity() {
        let now = Instant::now();
        let snapshot = Snapshot::default();
        let mut history = History::default();
        for i in 0..800 {
            history.push(Sample::read(
                &snapshot,
                &[],
                now + Duration::from_secs(i),
                false,
            ));
        }
        let latest = now + Duration::from_secs(799);
        assert_eq!(history.window(latest, HISTORY_SECONDS).count(), 601);
        assert_eq!(history.window(latest, 60).count(), 61);
        history.prune(latest + Duration::from_secs(601));
        assert_eq!(history.0.len(), 0);
    }

    #[test]
    fn telemetry_does_not_relabel_fan_two_as_fan_one_if_fan_one_is_missing() {
        let fans = [Fan {
            index: 2,
            label: None,
            min: Some(1350),
            max: Some(5777),
        }];
        let snapshot = Snapshot {
            fans: vec![FanReading {
                actual: Some(2800),
                target: Some(2900),
            }],
            ..Default::default()
        };
        let sample = Sample::read(&snapshot, &fans, Instant::now(), false);
        assert_eq!(sample.actual, [None, Some(2800)]);
        assert_eq!(sample.target, [None, Some(2900)]);
    }
}
