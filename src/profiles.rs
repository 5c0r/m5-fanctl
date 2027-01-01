use std::fmt;
use std::fs::{self, DirBuilder, File, Metadata, Permissions};
use std::io::{self, BufReader, Read, Write};
use std::marker::PhantomData;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::Path;

use rustix::fs::{Mode, OFlags};
use rustix::process::geteuid;
use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};

use crate::hardware::Fan;
use crate::policy::PowerProfile;

pub const PATH: &str = "/var/lib/m5-fanctl/profiles.json";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scope {
    #[default]
    OneForAll,
    ByProfile,
}

impl fmt::Display for Scope {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::OneForAll => "One for all",
            Self::ByProfile => "By power profile",
        })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
pub enum Profile {
    #[default]
    #[serde(deserialize_with = "deserialize_auto")]
    Auto,
    Fixed {
        rpm: [u32; 2],
    },
    Curve {
        points: Vec<[u32; 3]>,
    },
}

// Serde's internally tagged unit visitor otherwise discards extra fields.
fn deserialize_auto<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Empty {}
    Empty::deserialize(deserializer).map(|_| ())
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Profiles {
    #[serde(deserialize_with = "deserialize_scope")]
    pub scope: Scope,
    #[serde(deserialize_with = "deserialize_shared")]
    pub shared: Profile,
    #[serde(rename = "low-power", deserialize_with = "deserialize_low_power")]
    pub low_power: Profile,
    #[serde(deserialize_with = "deserialize_balanced")]
    pub balanced: Profile,
    #[serde(deserialize_with = "deserialize_performance")]
    pub performance: Profile,
}

// Require named JSON fields rather than Serde's positional struct representation.
fn deserialize_object<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Object<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
            out.write_str("a JSON object")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Object(PhantomData))
}

fn deserialize_scope<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Scope, D::Error> {
    Scope::deserialize(deserializer)
        .map_err(|err| serde::de::Error::custom(format_args!("scope: {err}")))
}

// Internally tagged enum errors don't otherwise identify the containing rule.
macro_rules! deserialize_field {
    ($name:ident, $field:literal) => {
        fn $name<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Profile, D::Error> {
            deserialize_object(deserializer)
                .map_err(|err| serde::de::Error::custom(format_args!("{}: {err}", $field)))
        }
    };
}

deserialize_field!(deserialize_shared, "shared");
deserialize_field!(deserialize_low_power, "low-power");
deserialize_field!(deserialize_balanced, "balanced");
deserialize_field!(deserialize_performance, "performance");

impl Profiles {
    pub fn rule_for(&self, profile: PowerProfile) -> &Profile {
        match (self.scope, profile) {
            (Scope::OneForAll, _) => &self.shared,
            (Scope::ByProfile, PowerProfile::LowPower) => &self.low_power,
            (Scope::ByProfile, PowerProfile::Balanced) => &self.balanced,
            (Scope::ByProfile, PowerProfile::Performance) => &self.performance,
        }
    }

    pub fn validate(&self, fans: &[Fan; 2]) -> io::Result<()> {
        for (field, rule) in [
            ("shared", &self.shared),
            ("low-power", &self.low_power),
            ("balanced", &self.balanced),
            ("performance", &self.performance),
        ] {
            rule.validate(fans)
                .map_err(|err| invalid(format!("{field}.{err}")))?;
        }
        Ok(())
    }
}

impl Profile {
    pub fn mode_name(&self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Fixed { .. } => "Fixed RPM",
            Self::Curve { .. } => "Curve",
        }
    }

    pub fn validate(&self, fans: &[Fan; 2]) -> io::Result<()> {
        match self {
            Self::Auto => Ok(()),
            Self::Fixed { rpm } => validate_rpm("rpm", *rpm, fans),
            Self::Curve { points } => {
                if !(2..=8).contains(&points.len()) {
                    return Err(invalid("points: expected 2–8 rows"));
                }
                for (i, &[temp, rpm1, rpm2]) in points.iter().enumerate() {
                    if temp > 79 {
                        return Err(invalid(format!("points[{i}][0]: expected 0–79°C")));
                    }
                    validate_rpm(&format!("points[{i}].rpm"), [rpm1, rpm2], fans)?;
                    if i > 0 {
                        let [prev_temp, prev_rpm1, prev_rpm2] = points[i - 1];
                        if temp <= prev_temp {
                            return Err(invalid(format!(
                                "points[{i}][0]: temperatures must strictly increase"
                            )));
                        }
                        for (fan, (rpm, prev)) in [(rpm1, prev_rpm1), (rpm2, prev_rpm2)]
                            .into_iter()
                            .enumerate()
                        {
                            if rpm < prev {
                                return Err(invalid(format!(
                                    "points[{i}].rpm[{fan}]: Fan {} RPM must not decrease",
                                    fan + 1
                                )));
                            }
                        }
                    }
                }
                Ok(())
            }
        }
    }
}

fn validate_rpm(field: &str, rpm: [u32; 2], fans: &[Fan; 2]) -> io::Result<()> {
    for (i, (rpm, fan)) in rpm.into_iter().zip(fans).enumerate() {
        let Some((min, max)) = fan
            .min
            .zip(fan.max)
            .filter(|&(min, max)| min > 0 && min < max)
        else {
            return Err(invalid(format!(
                "{field}[{i}]: Fan {} RPM bounds unavailable",
                i + 1
            )));
        };
        if !(min..=max).contains(&rpm) {
            return Err(invalid(format!(
                "{field}[{i}]: Fan {} RPM {rpm} outside {min}–{max}",
                i + 1
            )));
        }
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn at_path(path: &Path, err: io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("{}: {err}", path.display()))
}

fn directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn check_storage(metadata: &Metadata, owner: u32, dir: bool) -> io::Result<()> {
    if !(if dir {
        metadata.is_dir()
    } else {
        metadata.is_file()
    }) {
        return Err(invalid(if dir {
            "expected a directory, not a symlink or other file type"
        } else {
            "expected a regular file, not a symlink or other file type"
        }));
    }
    if metadata.uid() != owner || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected owner or writable by group/others",
        ));
    }
    Ok(())
}

pub fn load_profiles(path: &Path, fans: &[Fan; 2]) -> io::Result<Profiles> {
    load_owned(path, fans, 0).map_err(|err| at_path(path, err))
}

pub(crate) fn load_owned(path: &Path, fans: &[Fan; 2], owner: u32) -> io::Result<Profiles> {
    let dir = directory(path);
    match fs::symlink_metadata(dir) {
        Ok(metadata) => check_storage(&metadata, owner, true).map_err(|err| at_path(dir, err))?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Profiles::default()),
        Err(err) => return Err(at_path(dir, err)),
    }
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = match rustix::fs::open(path, flags, Mode::empty()).map_err(io::Error::from) {
        Ok(fd) => File::from(fd),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Profiles::default()),
        Err(err) => return Err(err),
    };
    check_storage(&file.metadata()?, owner, false)?;
    decode_profiles(BufReader::new(file), fans)
}

pub fn parse_profiles(json: &str, fans: &[Fan; 2]) -> io::Result<Profiles> {
    decode_profiles(json.as_bytes(), fans)
}

fn decode_profiles(reader: impl Read, fans: &[Fan; 2]) -> io::Result<Profiles> {
    #[derive(Deserialize)]
    #[serde(transparent)]
    struct Document(#[serde(deserialize_with = "deserialize_object")] Profiles);

    let Document(profiles) = serde_json::from_reader(reader).map_err(|err| {
        io::Error::new(
            err.io_error_kind().unwrap_or(io::ErrorKind::InvalidData),
            err,
        )
    })?;
    profiles.validate(fans)?;
    Ok(profiles)
}

pub fn save_profiles(path: &Path, profiles: &Profiles) -> io::Result<()> {
    if !geteuid().is_root() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Save requires root",
        ));
    }
    save_owned(path, profiles, 0).map_err(|err| at_path(path, err))
}

pub(crate) fn save_owned(path: &Path, profiles: &Profiles, owner: u32) -> io::Result<()> {
    let dir = directory(path);
    match fs::symlink_metadata(dir) {
        Ok(_) => (),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match DirBuilder::new().mode(0o755).create(dir) {
                Ok(()) => fs::set_permissions(dir, Permissions::from_mode(0o755))?,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
                Err(err) => return Err(at_path(dir, err)),
            }
        }
        Err(err) => return Err(at_path(dir, err)),
    }
    let metadata = fs::symlink_metadata(dir)?;
    check_storage(&metadata, owner, true).map_err(|err| at_path(dir, err))?;
    if metadata.mode() & 0o7777 != 0o755 {
        return Err(invalid(format!(
            "{}: expected directory permissions 0755",
            dir.display()
        )));
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) => check_storage(&metadata, owner, false)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(err),
    }

    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(temporary.as_file_mut(), profiles)?;
    temporary.write_all(b"\n")?;
    temporary.flush()?;
    temporary
        .as_file()
        .set_permissions(Permissions::from_mode(0o644))?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
pub(crate) const EXAMPLE: &str = r#"{
  "scope": "by-profile",
  "shared": {"mode": "fixed", "rpm": [2500, 2700]},
  "low-power": {"mode": "auto"},
  "balanced": {"mode": "curve", "points": [[55, 1500, 1500], [65, 2200, 2400], [75, 3800, 4100]]},
  "performance": {"mode": "fixed", "rpm": [3000, 3200]}
}
"#;

#[cfg(test)]
pub(crate) fn fixture_fans() -> [Fan; 2] {
    [(1, 5349), (2, 5777)].map(|(index, max)| Fan {
        index,
        label: None,
        min: Some(1350),
        max: Some(max),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn missing_settings_default_and_example_round_trips_both_scopes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("settings");
        let path = dir.join("profiles.json");
        let owner = geteuid().as_raw();
        let fans = fixture_fans();
        let power_profiles = [
            PowerProfile::LowPower,
            PowerProfile::Balanced,
            PowerProfile::Performance,
        ];
        let defaults = load_owned(&path, &fans, owner).unwrap();
        assert_eq!(defaults.scope, Scope::OneForAll);
        assert!(
            power_profiles
                .iter()
                .all(|&power| defaults.rule_for(power) == &Profile::Auto)
        );
        assert_eq!(
            load_owned(&tmp.path().join("profiles.json"), &fans, owner).unwrap(),
            defaults
        );

        let mut example: Profiles = serde_json::from_str(EXAMPLE).unwrap();
        assert_eq!(example.rule_for(PowerProfile::LowPower), &Profile::Auto);
        assert_eq!(
            example.rule_for(PowerProfile::Performance),
            &Profile::Fixed { rpm: [3000, 3200] }
        );
        save_owned(&path, &example, owner).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o7777, 0o755);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o644);
        assert_eq!(load_owned(&path, &fans, owner).unwrap(), example);
        let open_reader = File::open(&path).unwrap();

        example.scope = Scope::OneForAll;
        save_owned(&path, &example, owner).unwrap();
        let before_replace: Profiles =
            serde_json::from_reader(BufReader::new(open_reader)).unwrap();
        assert_eq!(before_replace.scope, Scope::ByProfile);
        let reloaded = load_owned(&path, &fans, owner).unwrap();
        assert_eq!(reloaded, example);
        for power in power_profiles {
            assert_eq!(
                reloaded.rule_for(power),
                &Profile::Fixed { rpm: [2500, 2700] }
            );
        }
    }

    #[test]
    fn zero_degree_first_knot_survives_saving_and_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profiles.json");
        let owner = geteuid().as_raw();
        let fans = fixture_fans();
        let mut settings: Profiles = serde_json::from_str(EXAMPLE).unwrap();
        let Profile::Curve { points } = &mut settings.balanced else {
            panic!("expected a curve");
        };
        points[0][0] = 0;
        save_owned(&path, &settings, owner).unwrap();
        assert_eq!(load_owned(&path, &fans, owner).unwrap(), settings);
    }

    #[test]
    fn rejects_bad_json_and_invalid_rules_even_when_not_selected() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("profiles.json");
        let owner = geteuid().as_raw();
        let fans = fixture_fans();
        for (from, to, diagnostic) in [
            ("\"by-profile\"", "\"other\"", "scope"),
            ("\"shared\"", "\"extra\"", "extra"),
            (
                "\"scope\":",
                "\"scope\":\"by-profile\", \"scope\":",
                "duplicate field `scope`",
            ),
            (
                "  \"low-power\": {\"mode\": \"auto\"},\n",
                "",
                "missing field `low-power`",
            ),
            (
                "\"mode\": \"auto\"",
                "\"mode\": \"auto\", \"rpm\": [1500, 1500]",
                "low-power: unknown field `rpm`",
            ),
            (
                "\"mode\": \"auto\"",
                "\"mode\": \"auto\", \"mode\": \"auto\"",
                "duplicate field `mode`",
            ),
            (
                "\"rpm\": [2500, 2700]",
                "\"rpm\": [2500, 2700], \"rpm\": [2500, 2700]",
                "shared: duplicate field `rpm`",
            ),
            ("[2500, 2700]", "[2500, \"fast\"]", "shared:"),
            ("[2500, 2700]", "[5350, 5350]", "shared.rpm[0]"),
            ("[2500, 2700]", "[2500, 5778]", "shared.rpm[1]"),
            (
                "[65, 2200, 2400]",
                "[55, 2200, 2400]",
                "balanced.points[1][0]",
            ),
            (
                "[65, 2200, 2400]",
                "[65, 2200, 1499]",
                "balanced.points[1].rpm[1]",
            ),
            (
                "[75, 3800, 4100]",
                "[80, 3800, 4100]",
                "balanced.points[2][0]",
            ),
            (
                "[55, 1500, 1500], [65, 2200, 2400], ",
                "",
                "balanced.points:",
            ),
        ] {
            fs::write(&path, EXAMPLE.replacen(from, to, 1)).unwrap();
            let err = load_owned(&path, &fans, owner).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(
                err.to_string().contains(diagnostic),
                "expected {diagnostic}: {err}"
            );
        }
        for malformed in [
            "{",
            r#"["one-for-all", {"mode":"auto"}, {"mode":"auto"}, {"mode":"auto"}, {"mode":"auto"}]"#,
        ] {
            fs::write(&path, malformed).unwrap();
            assert_eq!(
                load_owned(&path, &fans, owner).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn refuses_unsafe_storage_without_replacing_previous_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = geteuid().as_raw();
        let real_dir = tmp.path().join("real");
        let real = real_dir.join("profiles.json");
        let profiles: Profiles = serde_json::from_str(EXAMPLE).unwrap();
        save_owned(&real, &profiles, owner).unwrap();
        let previous = fs::read(&real).unwrap();
        let replacement = Profiles::default();

        let linked_dir = tmp.path().join("linked");
        symlink(&real_dir, &linked_dir).unwrap();
        assert!(save_owned(&linked_dir.join("profiles.json"), &replacement, owner).is_err());
        let linked_file = real_dir.join("linked.json");
        symlink(&real, &linked_file).unwrap();
        assert!(save_owned(&linked_file, &replacement, owner).is_err());
        assert!(load_owned(&linked_file, &fixture_fans(), owner).is_err());
        let foreign_owner = if owner == 0 { 1 } else { 0 };
        assert!(save_owned(&real, &replacement, foreign_owner).is_err());
        fs::set_permissions(&real, Permissions::from_mode(0o666)).unwrap();
        assert!(save_owned(&real, &replacement, owner).is_err());
        fs::set_permissions(&real_dir, Permissions::from_mode(0o775)).unwrap();
        assert!(save_owned(&real, &replacement, owner).is_err());
        assert_eq!(fs::read(&real).unwrap(), previous);
    }

    #[test]
    fn production_save_does_not_create_storage_as_non_root() {
        if geteuid().is_root() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("settings");
        let err = save_profiles(&dir.join("profiles.json"), &Profiles::default()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!dir.exists());
    }
}
