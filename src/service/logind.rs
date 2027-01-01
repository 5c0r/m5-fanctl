use std::future::Future;
use std::io;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use async_io::Timer;
use futures_lite::{StreamExt, future::or};
use zbus::message::{Message, Type};
use zbus::{Connection, MatchRule, MessageStream, zvariant};

use super::gate::{Gate, Phase, Ticket};

const LOGIN_NAME: &str = "org.freedesktop.login1";
const LOGIN_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const BUS: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";
const RPC_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Logind {
    connection: Connection,
    owner: String,
}

impl Logind {
    async fn property<T>(&self, property: &str) -> io::Result<T>
    where
        T: TryFrom<zvariant::OwnedValue, Error = zvariant::Error>,
    {
        let msg = self
            .connection
            .call_method(
                Some(self.owner.as_str()),
                LOGIN_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(MANAGER, property),
            )
            .await
            .map_err(bus_error)?;
        let value: zvariant::OwnedValue = msg.body().deserialize().map_err(bus_error)?;
        T::try_from(value)
            .map_err(|err| io::Error::other(format!("invalid logind {property}: {err}")))
    }

    pub(super) async fn inhibit_sleep(&self, gate: &Gate, ticket: Ticket) -> io::Result<()> {
        timed(RPC_TIMEOUT, "logind sleep inhibitor", async {
            let reply = self
                .connection
                .call_method(
                    Some(self.owner.as_str()),
                    LOGIN_PATH,
                    Some(MANAGER),
                    "Inhibit",
                    &(
                        "sleep",
                        "m5-fanctld",
                        "Hand fan control back to the kernel before sleep",
                        "delay",
                    ),
                )
                .await
                .map_err(bus_error)?;
            let fd: zvariant::OwnedFd = reply.body().deserialize().map_err(bus_error)?;
            drop(reply);
            // Transfer ownership immediately so the watcher's deadline can
            // close the inhibitor even if the follow-up RPC stalls.
            gate.hold(ticket, fd.into())?;
            // A successful handle is not proof that PrepareForSleep wasn't
            // already emitted for this transition before the Inhibit arrived.
            if self.property::<bool>("PreparingForSleep").await? {
                return Err(io::Error::other("logind is preparing for sleep"));
            }
            Ok(())
        })
        .await
    }
}

pub(super) struct Watch {
    owner_changes: MessageStream,
    sleep_events: MessageStream,
    handoff_timeout: Duration,
}

impl Watch {
    pub(super) async fn subscribe(connection: &Connection) -> io::Result<(Self, Logind, Phase)> {
        timed(RPC_TIMEOUT, "logind sleep subscription", async {
            // Subscribe to ownership changes before resolving the well-known name.
            // Pin RPCs/signals to that unique owner; replacement requires a restart.
            let rule = MatchRule::builder()
                .msg_type(Type::Signal)
                .sender(BUS)
                .map_err(bus_error)?
                .path(BUS_PATH)
                .map_err(bus_error)?
                .interface(BUS)
                .map_err(bus_error)?
                .member("NameOwnerChanged")
                .map_err(bus_error)?
                .add_arg(LOGIN_NAME)
                .map_err(bus_error)?
                .build();
            let owner_changes = MessageStream::for_match_rule(rule, connection, None)
                .await
                .map_err(bus_error)?;
            let reply = connection
                .call_method(
                    Some(BUS),
                    BUS_PATH,
                    Some(BUS),
                    "GetNameOwner",
                    &(LOGIN_NAME,),
                )
                .await
                .map_err(bus_error)?;
            let owner: String = reply.body().deserialize().map_err(bus_error)?;
            if !owner.starts_with(':') {
                return Err(io::Error::other("logind has no unique system-bus owner"));
            }
            let rule = MatchRule::builder()
                .msg_type(Type::Signal)
                .sender(owner.as_str())
                .map_err(bus_error)?
                .path(LOGIN_PATH)
                .map_err(bus_error)?
                .interface(MANAGER)
                .map_err(bus_error)?
                .member("PrepareForSleep")
                .map_err(bus_error)?
                .build();
            let sleep_events = MessageStream::for_match_rule(rule, connection, None)
                .await
                .map_err(bus_error)?;
            let logind = Logind {
                connection: connection.clone(),
                owner,
            };
            let delay_us = logind.property::<u64>("InhibitDelayMaxUSec").await?;
            let handoff_timeout = (Duration::from_micros(delay_us) / 2).min(Duration::from_secs(1));
            if handoff_timeout.is_zero() {
                return Err(io::Error::other(
                    "logind has no sleep inhibitor delay budget",
                ));
            }
            let phase = if logind.property::<bool>("PreparingForSleep").await? {
                Phase::Sleeping
            } else {
                Phase::Awake
            };
            Ok((
                Self {
                    owner_changes,
                    sleep_events,
                    handoff_timeout,
                },
                logind,
                phase,
            ))
        })
        .await
    }

    pub(super) async fn run(
        mut self,
        gate: &Gate,
        worker: &JoinHandle<io::Result<()>>,
    ) -> io::Result<()> {
        enum Event {
            Owner(Option<zbus::Result<Message>>),
            Sleep(Option<zbus::Result<Message>>),
            Poll,
        }
        while gate.phase() != Phase::Stopped {
            if worker.is_finished() {
                return Err(io::Error::other("fan-control worker stopped unexpectedly"));
            }
            let event = or(
                async { Event::Owner(self.owner_changes.next().await) },
                or(
                    async { Event::Sleep(self.sleep_events.next().await) },
                    async {
                        Timer::after(Duration::from_millis(50)).await;
                        Event::Poll
                    },
                ),
            )
            .await;
            match event {
                Event::Owner(Some(Ok(_))) => {
                    return Err(io::Error::other(
                        "logind changed owners; refusing to continue fan control",
                    ));
                }
                Event::Owner(None) | Event::Sleep(None) => {
                    return Err(io::Error::other("lost logind sleep monitoring"));
                }
                Event::Owner(Some(Err(err))) | Event::Sleep(Some(Err(err))) => {
                    return Err(bus_error(err));
                }
                Event::Sleep(Some(Ok(signal))) => {
                    let preparing: bool = signal.body().deserialize().map_err(bus_error)?;
                    if preparing {
                        gate.transition(Phase::Sleeping);
                        worker.thread().unpark();
                        wait_handoff(gate, self.handoff_timeout).await?;
                    } else if gate.phase() == Phase::Sleeping {
                        gate.transition(Phase::Awake);
                        worker.thread().unpark();
                    } else if gate.phase() == Phase::Awake {
                        return Err(io::Error::other(
                            "logind reported resume without sleep preparation",
                        ));
                    }
                }
                Event::Poll => (),
            }
        }
        Ok(())
    }
}

async fn wait_handoff(gate: &Gate, budget: Duration) -> io::Result<()> {
    let deadline = Instant::now() + budget;
    while gate.holds_inhibitor() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            // Do not trap sleep if a sysfs operation is stuck. The gate already
            // fences every subsequent positive transfer; the kernel lease backs us up.
            gate.close_inhibitor();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "sleep handoff timed out; kernel lease is the fallback",
            ));
        }
        Timer::after(remaining.min(Duration::from_millis(10))).await;
    }
    Ok(())
}

pub(super) async fn timed<T>(
    duration: Duration,
    operation: &str,
    run: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    or(run, async {
        Timer::after(duration).await;
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{operation} timed out"),
        ))
    })
    .await
}

fn bus_error(err: zbus::Error) -> io::Error {
    io::Error::other(format!("system bus/logind: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn blocked_handoff_closes_the_delay_fd_without_reopening_control() {
        let gate = Gate::new(Arc::new(AtomicBool::new(false)), Phase::Awake);
        let ticket = gate.ticket().unwrap();
        let (inhibitor, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        gate.hold(ticket, inhibitor.into()).unwrap();
        gate.transition(Phase::Sleeping);
        let err = async_io::block_on(wait_handoff(&gate, Duration::ZERO)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert!(gate.ticket().is_err());
    }
}
