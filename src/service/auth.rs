use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use crate::ipc::{APPLY_ACTION, AUTO_ACTION, SAVE_ACTION};
use async_io::Timer;
use futures_lite::future::or;
use zbus::message::Header;
use zbus::zvariant::Value;
use zbus::{Connection, fdo};

const AUTHORITY_NAME: &str = "org.freedesktop.PolicyKit1";
const AUTHORITY_PATH: &str = "/org/freedesktop/PolicyKit1/Authority";
const AUTHORITY_IFACE: &str = "org.freedesktop.PolicyKit1.Authority";
const ALLOW_USER_INTERACTION: u32 = 1;
const ADMIN_LIMIT: usize = 3;

#[derive(Clone, Copy)]
pub(super) enum Action {
    Save,
    Apply,
    Auto,
}

impl Action {
    fn policy(self) -> (&'static str, u32, Duration) {
        match self {
            Self::Save => (SAVE_ACTION, ALLOW_USER_INTERACTION, Duration::from_secs(90)),
            Self::Apply => (
                APPLY_ACTION,
                ALLOW_USER_INTERACTION,
                Duration::from_secs(90),
            ),
            Self::Auto => (AUTO_ACTION, 0, Duration::from_secs(3)),
        }
    }
}

#[derive(Default)]
pub(super) struct Authorizer {
    admin: AtomicUsize,
    auto: AtomicUsize,
    serial: AtomicU64,
}

pub(super) struct Permit<'a>(&'a AtomicUsize);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Authorizer {
    pub(super) fn acquire(&self, action: Action) -> fdo::Result<Permit<'_>> {
        // Admin prompts cannot consume the slot reserved for immediate Auto.
        let (counter, limit) = match action {
            Action::Auto => (&self.auto, 1),
            _ => (&self.admin, ADMIN_LIMIT),
        };
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            if current >= limit {
                return Err(fdo::Error::LimitsExceeded(
                    "too many fan-control requests in progress".into(),
                ));
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(Permit(counter)),
                Err(updated) => current = updated,
            }
        }
    }

    pub(super) async fn check(
        &self,
        connection: &Connection,
        header: &Header<'_>,
        action: Action,
    ) -> fdo::Result<()> {
        let sender = sender_name(header)?;
        let id = format!("m5-fanctld-{}", self.serial.fetch_add(1, Ordering::Relaxed));
        let (action_id, flags, timeout) = action.policy();
        let payload = (
            subject(sender),
            action_id,
            HashMap::<&str, &str>::new(),
            flags,
            id.as_str(),
        );
        let call = connection.call_method(
            Some(AUTHORITY_NAME),
            AUTHORITY_PATH,
            Some(AUTHORITY_IFACE),
            "CheckAuthorization",
            &payload,
        );
        let Some(reply) = or(async { Some(call.await) }, async {
            Timer::after(timeout).await;
            None
        })
        .await
        else {
            // Cancel an expired desktop prompt, not just our wait for its result.
            let cancellation = (id.as_str(),);
            let cancel = connection.call_method(
                Some(AUTHORITY_NAME),
                AUTHORITY_PATH,
                Some(AUTHORITY_IFACE),
                "CancelCheckAuthorization",
                &cancellation,
            );
            or(
                async {
                    let _ = cancel.await;
                },
                async {
                    Timer::after(Duration::from_secs(1)).await;
                },
            )
            .await;
            return Err(fdo::Error::TimedOut(
                "Polkit authorization timed out".into(),
            ));
        };
        let body = reply.map_err(unavailable)?.body();
        let (authorized, _, _): (bool, bool, HashMap<String, String>) =
            body.deserialize().map_err(unavailable)?;
        if !authorized {
            return Err(fdo::Error::AccessDenied(
                "Polkit did not authorize this action".into(),
            ));
        }
        Ok(())
    }
}

fn sender_name<'a>(header: &'a Header<'_>) -> fdo::Result<&'a str> {
    header
        .sender()
        .map(|name| name.as_str())
        .filter(|name| name.starts_with(':'))
        .ok_or_else(|| fdo::Error::AccessDenied("a unique system-bus sender is required".into()))
}

fn subject(sender: &str) -> (&'static str, HashMap<&'static str, Value<'_>>) {
    (
        "system-bus-name",
        HashMap::from([("name", Value::from(sender))]),
    )
}

fn unavailable(err: zbus::Error) -> fdo::Error {
    fdo::Error::Failed(format!("Polkit authorization unavailable: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Message;
    use zbus::zvariant::{OwnedValue, Str};

    #[test]
    fn authorization_subject_comes_from_the_bus_header_not_the_body() {
        let message = Message::method_call("/io/github/m5fanctl/Controller", "Apply")
            .unwrap()
            .sender(":1.57")
            .unwrap()
            .build(&(42u64, ":1.1"))
            .unwrap();
        let header = message.header();
        let subject = subject(sender_name(&header).unwrap());
        let check = Message::method_call(AUTHORITY_PATH, "CheckAuthorization")
            .unwrap()
            .build(&(
                subject,
                APPLY_ACTION,
                HashMap::<&str, &str>::new(),
                1u32,
                "check-1",
            ))
            .unwrap();
        let body = check.body();
        assert_eq!(body.signature().to_string_no_parens(), "(sa{sv})sa{ss}us");
        let ((kind, fields), _, _, _, _): (
            (String, HashMap<String, OwnedValue>),
            String,
            HashMap<String, String>,
            u32,
            String,
        ) = body.deserialize().unwrap();
        assert_eq!(kind, "system-bus-name");
        assert_eq!(fields.len(), 1);
        assert_eq!(
            <&Str<'_>>::try_from(&fields["name"]).unwrap().as_str(),
            ":1.57"
        );

        let no_sender = Message::method_call(AUTHORITY_PATH, "Apply")
            .unwrap()
            .build(&(42u64,))
            .unwrap();
        assert!(sender_name(&no_sender.header()).is_err());
    }

    #[test]
    fn auto_cannot_prompt_and_has_room_even_with_admin_prompts_outstanding() {
        let auth = Authorizer::default();
        let permits: Vec<_> = (0..ADMIN_LIMIT)
            .map(|_| auth.acquire(Action::Apply).unwrap())
            .collect();
        assert!(auth.acquire(Action::Save).is_err());
        let auto = auth.acquire(Action::Auto).unwrap();
        assert_eq!(Action::Auto.policy().1, 0);
        assert_eq!(Action::Apply.policy().1, ALLOW_USER_INTERACTION);
        assert_eq!(Action::Save.policy().1, ALLOW_USER_INTERACTION);
        drop(auto);
        drop(permits);
        assert!(auth.acquire(Action::Save).is_ok());
    }
}
