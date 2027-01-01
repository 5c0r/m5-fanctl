mod auth;
mod gate;
mod logind;
mod worker;

use std::fs::File;
use std::future::pending;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use crate::control::{SignalFlag, session_lock};
use crate::hardware::{Hardware, discover};
use crate::ipc::{BUS_NAME, MAX_CONFIG_BYTES, OBJECT_PATH};
use async_io::Timer;
use futures_lite::future::or;
use zbus::message::Header;
use zbus::{Connection, fdo};

use auth::{Action, Authorizer};
use gate::{Gate, Phase};
use logind::{Watch, timed};
use worker::{Client, Mutation};

struct Service {
    client: Client,
    authorizer: Authorizer,
}

#[zbus::interface(name = "io.github.m5fanctl.Controller1")]
impl Service {
    fn get_state(&self) -> fdo::Result<String> {
        serde_json::to_string(&self.client.state())
            .map_err(|err| fdo::Error::Failed(err.to_string()))
    }

    async fn save_profiles(
        &self,
        expected_revision: u64,
        json: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> fdo::Result<u64> {
        if json.len() > MAX_CONFIG_BYTES {
            return Err(fdo::Error::InvalidArgs(format!(
                "profile JSON exceeds {MAX_CONFIG_BYTES} bytes"
            )));
        }
        let ticket = self.client.gate.ticket().map_err(failed)?;
        let _permit = self.authorizer.acquire(Action::Save)?;
        self.authorizer.check(bus, &header, Action::Save).await?;
        self.client
            .submit(
                ticket,
                Mutation::Save {
                    expected_revision,
                    json: json.to_owned(),
                },
            )
            .await
    }

    async fn apply(
        &self,
        expected_revision: u64,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> fdo::Result<()> {
        let ticket = self.client.gate.ticket().map_err(failed)?;
        let _permit = self.authorizer.acquire(Action::Apply)?;
        self.authorizer.check(bus, &header, Action::Apply).await?;
        self.client
            .submit(ticket, Mutation::Apply { expected_revision })
            .await
            .map(|_| ())
    }

    async fn auto(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] bus: &Connection,
    ) -> fdo::Result<()> {
        let _permit = self.authorizer.acquire(Action::Auto)?;
        self.authorizer.check(bus, &header, Action::Auto).await?;
        let ticket = self.client.gate.ticket().map_err(failed)?;
        self.client.submit(ticket, Mutation::Auto).await.map(|_| ())
    }
}

pub fn run() -> io::Result<()> {
    let signals = SignalFlag::register()?;
    let lock = session_lock()?;
    let hw = discover(Path::new("/sys"))?;
    async_io::block_on(serve(hw, lock, &signals))
}

async fn serve(hw: Hardware, lock: File, signals: &SignalFlag) -> io::Result<()> {
    let connection = timed(Duration::from_secs(3), "system-bus connection", async {
        Connection::system().await.map_err(bus_error)
    })
    .await?;
    let (watch, logind, phase) = Watch::subscribe(&connection).await?;
    let gate = Arc::new(Gate::new(Arc::clone(&signals.stop), phase));
    let (client, worker) = worker::start(hw, lock, logind, Arc::clone(&gate))?;
    let service = Service {
        client,
        authorizer: Authorizer::default(),
    };

    // Run the sleep watcher before exposing the service name, and keep it active
    // throughout start-up. Acquiring the name signals readiness to systemd.
    let result = or(watch.run(&gate, &worker), async {
        timed(
            Duration::from_secs(3),
            "system-bus service registration",
            async {
                connection
                    .object_server()
                    .at(OBJECT_PATH, service)
                    .await
                    .map_err(bus_error)?;
                connection.request_name(BUS_NAME).await.map_err(bus_error)
            },
        )
        .await?;
        pending().await
    })
    .await;
    let cleanup = stop_worker(&gate, worker).await;
    match (result, cleanup) {
        (Ok(()), other) | (other, Ok(())) => other,
        (Err(err), Err(cleanup)) => Err(io::Error::new(err.kind(), format!("{err}; {cleanup}"))),
    }
}

async fn stop_worker(gate: &Gate, worker: JoinHandle<io::Result<()>>) -> io::Result<()> {
    gate.transition(Phase::Stopped);
    worker.thread().unpark();
    let result = timed(
        Duration::from_secs(2),
        "shutdown handoff (kernel lease is the fallback)",
        async {
            while !worker.is_finished() {
                Timer::after(Duration::from_millis(10)).await;
            }
            worker
                .join()
                .map_err(|_| io::Error::other("fan-control worker panicked"))?
        },
    )
    .await;
    gate.close_inhibitor();
    result
}

fn failed(err: io::Error) -> fdo::Error {
    fdo::Error::Failed(err.to_string())
}

fn bus_error(err: zbus::Error) -> io::Error {
    io::Error::other(format!("system bus: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{INTERFACE, ServiceState};
    use zbus::object_server::Interface;

    #[test]
    fn versioned_methods_expose_only_the_contract_arguments() {
        let service = Service {
            client: worker::fixture_client(),
            authorizer: Authorizer::default(),
        };
        assert_eq!(Service::name().as_str(), INTERFACE);
        let mut xml = String::new();
        service.introspect_to_writer(&mut xml, 0);
        for (method, types) in [
            ("GetState", &["s"][..]),
            ("SaveProfiles", &["t", "s", "t"][..]),
            ("Apply", &["t"][..]),
            ("Auto", &[][..]),
        ] {
            let start = format!("<method name=\"{method}\">");
            let args = xml
                .split_once(&start)
                .unwrap()
                .1
                .split_once("</method>")
                .unwrap()
                .0;
            let found: Vec<_> = args
                .match_indices("type=\"")
                .map(|(index, prefix)| args[index + prefix.len()..].split_once('"').unwrap().0)
                .collect();
            assert_eq!(found, types);
        }
        let state: ServiceState = serde_json::from_str(&service.get_state().unwrap()).unwrap();
        assert!(!state.armed);
        assert_eq!(state.requested, [None, None]);
    }
}
