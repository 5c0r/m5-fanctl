//! Versioned local system-bus protocol shared by the desktop and controller.

use std::io;

use serde::{Deserialize, Serialize};

use crate::control::ControlView;
use crate::hardware::{Fan, Hardware, Snapshot, Trip};
use crate::profiles::Profiles;

pub const BUS_NAME: &str = "io.github.m5fanctl.Controller";
pub const INTERFACE: &str = "io.github.m5fanctl.Controller1";
pub const OBJECT_PATH: &str = "/io/github/m5fanctl/Controller";
pub const SAVE_ACTION: &str = "io.github.m5fanctl.save";
pub const APPLY_ACTION: &str = "io.github.m5fanctl.apply";
pub const AUTO_ACTION: &str = "io.github.m5fanctl.auto";
pub const MAX_CONFIG_BYTES: usize = 16 * 1024;

/// The RPM, profile, and temperature fields are readbacks and not proof of ownership.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ServiceState {
    pub machine: String,
    pub kernel: String,
    pub supported: bool,
    pub snapshot: Snapshot,
    pub fans: Vec<Fan>,
    pub trips: Vec<Trip>,
    pub limit_mc: Option<i32>,
    pub revision: u64,
    pub profiles: Option<Profiles>,
    pub config_error: Option<String>,
    pub armed: bool,
    pub state: String,
    pub requested: [Option<u32>; 2],
    pub renew_in_s: Option<u64>,
    pub fault: Option<String>,
}

impl ServiceState {
    pub fn monitor(hw: &Hardware, snapshot: Snapshot, settings: io::Result<Profiles>) -> Self {
        let (profiles, config_error) = match settings {
            Ok(profiles) => (Some(profiles), None),
            Err(err) => (None, Some(err.to_string())),
        };
        Self {
            machine: hw.machine.clone(),
            kernel: hw.kernel.clone(),
            supported: hw.positive_eligible(),
            snapshot,
            fans: hw.fans.clone(),
            trips: hw.trips.clone(),
            limit_mc: hw.limit_mc,
            revision: 0,
            profiles,
            config_error,
            armed: false,
            state: "PREVIEW".into(),
            requested: [None, None],
            renew_in_s: None,
            fault: None,
        }
    }

    pub fn update_control(&mut self, view: &ControlView) {
        self.armed = view.armed;
        self.state = view.state.into();
        self.requested = view.requested;
        self.renew_in_s = view
            .renew_in
            .map(|left| left.as_secs() + u64::from(left.subsec_nanos() != 0));
        self.fault.clone_from(&view.fault);
    }
}

#[zbus::proxy(
    interface = "io.github.m5fanctl.Controller1",
    default_service = "io.github.m5fanctl.Controller",
    default_path = "/io/github/m5fanctl/Controller"
)]
pub trait Control {
    fn get_state(&self) -> zbus::Result<String>;
    fn save_profiles(&self, expected_revision: u64, json: &str) -> zbus::Result<u64>;
    fn apply(&self, expected_revision: u64) -> zbus::Result<()>;
    fn auto(&self) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::{fixture::Fixture, sample};

    #[test]
    fn preview_protocol_is_disarmed_and_preserves_a_missing_config_error() {
        let fixture = Fixture::new();
        let hw = fixture.discover();
        let state = ServiceState::monitor(&hw, sample(&hw), Err(io::Error::other("bad settings")));
        let round_trip: ServiceState =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!(round_trip.snapshot.fans.len(), 2);
        assert_eq!(round_trip.config_error.as_deref(), Some("bad settings"));
        assert!(round_trip.profiles.is_none() && !round_trip.armed);
        assert_eq!(round_trip.requested, [None; 2]);
    }
}
