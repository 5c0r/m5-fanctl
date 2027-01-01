use std::error::Error;
use std::path::Path;
use std::time::{Duration, Instant};

use m5_fanctl::hardware::{Hardware, discover, sample};
use m5_fanctl::ipc::{BUS_NAME, INTERFACE, OBJECT_PATH, ServiceState};
use m5_fanctl::profiles::{PATH, load_profiles};

use zbus::{Connection, Proxy, connection, fdo, proxy::MethodFlags};

use crate::model::Version;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

pub enum Reading {
    Service {
        state: ServiceState,
        version: Version,
    },
    Local {
        state: Option<ServiceState>,
        reason: String,
    },
}

#[derive(Default)]
pub struct Poller {
    connection: Option<Connection>,
    local: Option<Hardware>,
    next_discovery: Option<Instant>,
    retry: Option<(Instant, String)>,
    local_error: Option<String>,
}

impl Poller {
    pub async fn read(&mut self, preview_only: bool) -> Reading {
        if preview_only {
            return self.read_local("Preview requested · no D-Bus requests".into());
        }
        if let Some((_, reason)) = self
            .retry
            .as_ref()
            .filter(|(next, _)| *next > Instant::now())
        {
            return self.read_local(reason.clone());
        }
        match self.read_service().await {
            Ok((state, version)) => {
                self.retry = None;
                Reading::Service { state, version }
            }
            Err(err) => {
                self.connection = None;
                let reason = format!("Service unavailable: {err}");
                self.retry = Some((Instant::now() + Duration::from_secs(5), reason.clone()));
                self.read_local(reason)
            }
        }
    }

    fn read_local(&mut self, mut reason: String) -> Reading {
        let now = Instant::now();
        if self.next_discovery.is_none_or(|next| next <= now) {
            self.next_discovery = Some(now + Duration::from_secs(10));
            match discover(Path::new("/sys")) {
                Ok(hw) => {
                    self.local = Some(hw);
                    self.local_error = None;
                }
                Err(err) => {
                    self.local = None;
                    self.local_error = Some(format!(" · Local sensors unavailable: {err}"));
                }
            }
        }
        if let Some(err) = &self.local_error {
            reason.push_str(err);
        }
        let state = self.local.as_ref().map(|hw| {
            let settings = hw
                .fan_pair()
                .ok_or_else(|| std::io::Error::other("Two verified fan indices are unavailable"))
                .and_then(|fans| load_profiles(Path::new(PATH), fans));
            ServiceState::monitor(hw, sample(hw), settings)
        });
        Reading::Local { state, reason }
    }

    async fn read_service(&mut self) -> Result<(ServiceState, Version)> {
        if self.connection.is_none() {
            self.connection = Some(
                connection::Builder::system()?
                    .method_timeout(Duration::from_secs(2))
                    .build()
                    .await?,
            );
        }
        let conn = self
            .connection
            .as_ref()
            .expect("connection was just initialized");
        let bus = fdo::DBusProxy::new(conn).await?;
        let owner = match bus.get_name_owner(BUS_NAME.try_into()?).await {
            Ok(owner) => owner,
            Err(fdo::Error::NameHasNoOwner(_)) => {
                // A harmless well-known-name read starts an activatable service.
                // Discard it: only an owner-addressed reply can version the editor.
                let activation = Proxy::new(conn, BUS_NAME, OBJECT_PATH, INTERFACE).await?;
                let _: String = activation.call("GetState", &()).await?;
                bus.get_name_owner(BUS_NAME.try_into()?).await?
            }
            Err(err) => return Err(err.into()),
        }
        .to_string();
        let control = Proxy::new(conn, owner.as_str(), OBJECT_PATH, INTERFACE).await?;
        let json: String = control.call("GetState", &()).await?;
        let state: ServiceState = serde_json::from_str(&json)?;
        let version = Version {
            bus: conn.server_guid().to_string(),
            owner,
            revision: state.revision,
        };
        Ok((state, version))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Save,
    Apply,
    Auto,
}

impl Operation {
    pub fn label(self) -> &'static str {
        match self {
            Self::Save => "Save",
            Self::Apply => "Apply",
            Self::Auto => "Auto",
        }
    }
}

pub async fn command(op: Operation, version: &Version, json: &str) -> Result<Option<u64>> {
    // Use the unique owner recorded at the user's action rather than silently
    // sending an approved command to a restarted service with the same revision.
    let conn = connection::Builder::system()?.build().await?;
    if conn.server_guid().to_string() != version.bus {
        return Err(
            "The system bus restarted; review the new service state before trying again.".into(),
        );
    }
    let bus = fdo::DBusProxy::new(&conn).await?;
    if bus.get_name_owner(BUS_NAME.try_into()?).await?.as_str() != version.owner {
        return Err(
            "The service restarted; review the new configuration before trying again.".into(),
        );
    }
    let control = Proxy::new(&conn, version.owner.as_str(), OBJECT_PATH, INTERFACE).await?;
    let flags = MethodFlags::AllowInteractiveAuth.into();
    match op {
        Operation::Save => {
            let revision = control
                .call_with_flags("SaveProfiles", flags, &(version.revision, json))
                .await?;
            Ok(Some(
                revision.ok_or("The service did not return a saved revision.")?,
            ))
        }
        Operation::Apply => {
            let _: Option<()> = control
                .call_with_flags("Apply", flags, &(version.revision,))
                .await?;
            Ok(None)
        }
        Operation::Auto => {
            let _: Option<()> = control.call_with_flags("Auto", flags, &()).await?;
            Ok(None)
        }
    }
}
