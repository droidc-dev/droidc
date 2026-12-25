//! A notification service for containers that have none.
//!
//! A desktop's shell owns `org.freedesktop.Notifications`, and `droidc host-link` reads what goes to
//! it as a bus monitor ([`crate::notifications`]). A container that only runs terminals has no shell:
//! `notify-send` and every libnotify program fail with `ServiceUnknown`, so nothing reaches Android.
//! This is the smallest service that makes those calls succeed: it hands out ids and says what it
//! supports, and the monitor mirrors the calls exactly as it does a shell's.
//!
//! It never stands in a real server's way. The name is taken only when nobody has it, a server that
//! asks to replace the owner gets it, and one that queues for it (GLib's `own_name` without flags)
//! is seen within [`POLL`] and given the name.
//!
//! No actions: a tap on Android opens the container, as for a shell's `org.freedesktop.Notifications`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::OwnedValue;

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
/// How often the queue behind the name is looked at.
const POLL: Duration = Duration::from_secs(2);
/// `NotificationClosed`'s reason for a `CloseNotification` call.
const CLOSED_BY_CALL: u32 = 3;

struct Server {
    next: AtomicU32,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Server {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app_name: String,
        replaces_id: u32,
        _app_icon: String,
        _summary: String,
        _body: String,
        _actions: Vec<String>,
        _hints: HashMap<String, OwnedValue>,
        _expire_timeout: i32,
    ) -> u32 {
        if replaces_id != 0 {
            return replaces_id;
        }
        // Never 0, which means "a new one" to the caller.
        loop {
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return id;
            }
        }
    }

    async fn close_notification(
        &self,
        id: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        Self::notification_closed(&emitter, id, CLOSED_BY_CALL).await?;
        Ok(())
    }

    fn get_capabilities(&self) -> Vec<String> {
        vec!["body".into(), "body-markup".into()]
    }

    fn get_server_information(&self) -> (String, String, String, String) {
        (
            "droidc".into(),
            "droidc".into(),
            crate::VERSION.into(),
            "1.2".into(),
        )
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;
}

/// Takes the name on `conn` if nobody has it. `false` when a server is already there.
pub fn serve(conn: &zbus::blocking::Connection) -> zbus::Result<bool> {
    use zbus::fdo::{RequestNameFlags as F, RequestNameReply as R};
    conn.object_server().at(
        PATH,
        Server {
            next: AtomicU32::new(1),
        },
    )?;
    match conn.request_name_with_flags(NAME, F::AllowReplacement | F::DoNotQueue) {
        Ok(R::PrimaryOwner | R::AlreadyOwner) => Ok(true),
        Ok(_) | Err(zbus::Error::NameTaken) => {
            let _ = conn.object_server().remove::<Server, _>(PATH);
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Whether the name is still ours and nobody waits for it; gives it up when somebody does.
pub fn keep(conn: &zbus::blocking::Connection) -> bool {
    let Ok(bus) = zbus::blocking::fdo::DBusProxy::new(conn) else {
        return false;
    };
    let Ok(name) = zbus::names::WellKnownName::try_from(NAME) else {
        return false;
    };
    let me = conn.unique_name().map(|n| n.to_string());
    let owner = bus
        .get_name_owner(name.clone().into())
        .ok()
        .map(|o| o.to_string());
    let waiting = bus.list_queued_owners(name).map(|q| q.len()).unwrap_or(1);
    if owner.is_some() && owner == me && waiting <= 1 {
        return true;
    }
    let _ = conn.release_name(NAME);
    let _ = conn.object_server().remove::<Server, _>(PATH);
    false
}

/// Serves on a connection of its own for as long as no real server wants the name.
pub fn start() {
    std::thread::spawn(|| {
        let conn = loop {
            match zbus::blocking::Connection::session() {
                Ok(c) => break c,
                Err(_) => std::thread::sleep(Duration::from_secs(1)),
            }
        };
        match serve(&conn) {
            Ok(true) => {
                eprintln!("host-link: notifications: no server in this container; serving {NAME}")
            }
            Ok(false) => return,
            Err(e) => {
                eprintln!("host-link: notifications: cannot serve {NAME}: {e}");
                return;
            }
        }
        while keep(&conn) {
            std::thread::sleep(POLL);
        }
        eprintln!("host-link: notifications: another server took {NAME}");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connect(address: &str) -> zbus::blocking::Connection {
        zbus::blocking::connection::Builder::address(address)
            .unwrap()
            .build()
            .unwrap()
    }

    type Call<'a> = (
        &'a str,
        u32,
        &'a str,
        &'a str,
        &'a str,
        Vec<&'a str>,
        HashMap<&'a str, OwnedValue>,
        i32,
    );

    fn notify(c: &zbus::blocking::Connection, replaces: u32) -> u32 {
        let call: Call = (
            "test",
            replaces,
            "",
            "Hello",
            "there",
            vec![],
            HashMap::new(),
            -1,
        );
        c.call_method(Some(NAME), PATH, Some(NAME), "Notify", &call)
            .unwrap()
            .body()
            .deserialize()
            .unwrap()
    }

    #[test]
    fn serves_until_a_real_server_wants_the_name() {
        let Some(daemon) = crate::test_support::BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let ours = connect(&daemon.address);
        assert!(serve(&ours).unwrap());
        assert!(keep(&ours));

        let app = connect(&daemon.address);
        let first = notify(&app, 0);
        assert_ne!(first, 0);
        assert_ne!(
            notify(&app, 0),
            first,
            "each new notification has its own id"
        );
        assert_eq!(notify(&app, first), first, "a replacement keeps its id");
        let caps: Vec<String> = app
            .call_method(Some(NAME), PATH, Some(NAME), "GetCapabilities", &())
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert!(caps.contains(&"body".to_string()) && !caps.contains(&"actions".to_string()));
        app.call_method(Some(NAME), PATH, Some(NAME), "CloseNotification", &(first,))
            .unwrap();

        // A second droidc (another terminal's host-link) leaves the first in charge.
        let second = connect(&daemon.address);
        assert!(!serve(&second).unwrap());
        assert!(keep(&ours));

        // A shell that queues for the name gets it at the next look.
        let shell = connect(&daemon.address);
        use zbus::fdo::RequestNameReply as R;
        let queue = zbus::fdo::RequestNameFlags::AllowReplacement.into();
        assert_eq!(
            shell.request_name_with_flags(NAME, queue).unwrap(),
            R::InQueue
        );
        assert!(!keep(&ours));
        let bus = zbus::blocking::fdo::DBusProxy::new(&app).unwrap();
        let owner = bus
            .get_name_owner(zbus::names::BusName::try_from(NAME).unwrap())
            .unwrap();
        assert_eq!(owner.as_str(), shell.unique_name().unwrap().as_str());
    }

    #[test]
    fn a_server_that_replaces_takes_over_at_once() {
        let Some(daemon) = crate::test_support::BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let ours = connect(&daemon.address);
        assert!(serve(&ours).unwrap());
        let shell = connect(&daemon.address);
        use zbus::fdo::{RequestNameFlags as F, RequestNameReply as R};
        assert_eq!(
            shell
                .request_name_with_flags(NAME, F::ReplaceExisting | F::DoNotQueue)
                .unwrap(),
            R::PrimaryOwner
        );
        assert!(!keep(&ours));
    }
}
