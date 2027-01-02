//! The ScreenCast portal backend (`org.freedesktop.impl.portal.ScreenCast`): a Linux app shares the
//! Android screen.
//!
//! In a meeting or a recorder, "share screen" goes to xdg-desktop-portal, which asks a backend for
//! a PipeWire video node. Where no desktop's own backend serves it (an app shown on its own has no
//! shell to capture), this one does: `Start` has the host ask the person with Android's own "share your
//! screen" question and, on a yes, bring up a node, which this then hands to the app. No node within
//! [`WAIT`] (the person said no) is a cancelled request. Closing the last session has the host stop.
//!
//! There is one source, the whole screen as Android shares it; windows, cursor modes and restore
//! tokens are not offered. [`crate::registration`] sets a preference for this interface in `portals.conf` only where no
//! other backend has it, so a desktop's own (GNOME's, KDE's), which shares the Linux desktop itself,
//! stays in charge where there is one.

use crate::host::{Host, Request};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

pub const INTERFACE: &str = "org.freedesktop.impl.portal.ScreenCast";
/// How long the host has to bring the node up, the person's answer included.
pub const WAIT: Duration = Duration::from_secs(60);
const RESPONSE_OK: u32 = 0;
const RESPONSE_CANCELLED: u32 = 1;
const RESPONSE_OTHER: u32 = 2;
/// `MONITOR` in the portal's source types.
const SOURCE_MONITOR: u32 = 1;
/// `Hidden` and `Embedded` cursor modes: whichever Android draws is what the app gets.
const CURSOR_MODES: u32 = 1 | 2;

pub(crate) struct Portal {
    host: Arc<dyn Host>,
    wait: Duration,
    /// Sessions that were started and not yet closed.
    sharing: Arc<Mutex<HashSet<String>>>,
}

impl Portal {
    pub(crate) fn new(host: Arc<dyn Host>) -> Portal {
        Portal {
            host,
            wait: WAIT,
            sharing: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

/// Stops sharing for `session`; tells the host when it was the last one.
fn stop(host: &dyn Host, sharing: &Mutex<HashSet<String>>, session: &str) {
    let last = {
        let mut s = sharing.lock().unwrap_or_else(|e| e.into_inner());
        s.remove(session) && s.is_empty()
    };
    if last {
        if let Err(e) = host.request(Request::ShareScreen { on: false }) {
            eprintln!("portal: screen share: {e}");
        }
    }
}

/// The portal's session object: closing it ends the share.
struct Session {
    path: String,
    host: Arc<dyn Host>,
    sharing: Arc<Mutex<HashSet<String>>>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl Session {
    async fn close(&self, #[zbus(object_server)] server: &zbus::ObjectServer) {
        stop(&*self.host, &self.sharing, &self.path);
        let _ = server.remove::<Session, _>(self.path.as_str()).await;
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

type Reply = (u32, HashMap<String, OwnedValue>);

#[zbus::interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl Portal {
    async fn create_session(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> Reply {
        let session = Session {
            path: session_handle.to_string(),
            host: self.host.clone(),
            sharing: self.sharing.clone(),
        };
        match server.at(session_handle.as_str(), session).await {
            Ok(true) => (RESPONSE_OK, HashMap::new()),
            _ => (RESPONSE_OTHER, HashMap::new()),
        }
    }

    /// Nothing to choose: there is the one screen.
    fn select_sources(
        &self,
        _handle: OwnedObjectPath,
        _session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedValue>,
    ) -> Reply {
        (RESPONSE_OK, HashMap::new())
    }

    async fn start(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        _options: HashMap<String, OwnedValue>,
    ) -> Reply {
        let session = session_handle.to_string();
        let first = {
            let mut s = self.sharing.lock().unwrap_or_else(|e| e.into_inner());
            let first = s.is_empty();
            s.insert(session.clone());
            first
        };
        if first {
            if let Err(e) = self.host.request(Request::ShareScreen { on: true }) {
                eprintln!("portal: screen share: {e}");
                stop(&*self.host, &self.sharing, &session);
                return (RESPONSE_OTHER, HashMap::new());
            }
        }
        let deadline = Instant::now() + self.wait;
        let node = loop {
            if let Some(id) = self.host.screen_node() {
                break Some(id);
            }
            if Instant::now() >= deadline {
                break None;
            }
            async_io::Timer::after(Duration::from_millis(500).min(self.wait)).await;
        };
        let Some(node) = node else {
            stop(&*self.host, &self.sharing, &session);
            return (RESPONSE_CANCELLED, HashMap::new());
        };
        let props: HashMap<&str, Value<'_>> =
            HashMap::from([("source_type", Value::from(SOURCE_MONITOR))]);
        let streams = Value::from(vec![(node, props)]);
        let mut results = HashMap::new();
        if let Ok(v) = OwnedValue::try_from(streams) {
            results.insert("streams".to_string(), v);
        }
        (RESPONSE_OK, results)
    }

    #[zbus(property)]
    fn available_source_types(&self) -> u32 {
        SOURCE_MONITOR
    }
    #[zbus(property)]
    fn available_cursor_modes(&self) -> u32 {
        CURSOR_MODES
    }
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_asks_the_host_hands_over_the_node_and_ends_with_its_session() {
        let Some(daemon) = crate::test_support::BusGuard::session() else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let addr = daemon.address.clone();
        let conn = |a: &str| {
            zbus::blocking::connection::Builder::address(a)
                .unwrap()
                .build()
                .unwrap()
        };
        let host = crate::fake::Fake::new();
        *host.screen.lock().unwrap() = Some(42);
        let asked = || -> Vec<bool> {
            let on = |r| matches!(r, Request::ShareScreen { on: true });
            host.requests().into_iter().map(on).collect()
        };
        let server = conn(addr.trim());
        let portal = Portal {
            wait: Duration::from_millis(300),
            ..Portal::new(host.clone())
        };
        let path = "/org/freedesktop/portal/desktop";
        server.object_server().at(path, portal).unwrap();
        let name = server.unique_name().unwrap().to_string();

        let app = conn(addr.trim());
        let obj = |p: &str| OwnedObjectPath::try_from(p).unwrap();
        let none = || HashMap::<&str, Value<'_>>::new();
        let session = "/org/freedesktop/portal/desktop/session/app/s1";
        let call = |method: &str, session: &str| -> Reply {
            let handle = obj("/org/freedesktop/portal/desktop/request/app/r1");
            let m = match method {
                "Start" => app.call_method(
                    Some(name.as_str()),
                    path,
                    Some(INTERFACE),
                    method,
                    &(handle, obj(session), "org.example.Meet", "", none()),
                ),
                _ => app.call_method(
                    Some(name.as_str()),
                    path,
                    Some(INTERFACE),
                    method,
                    &(handle, obj(session), "org.example.Meet", none()),
                ),
            };
            m.unwrap().body().deserialize().unwrap()
        };
        assert_eq!(call("CreateSession", session).0, RESPONSE_OK);
        assert_eq!(call("SelectSources", session).0, RESPONSE_OK);
        assert!(asked().is_empty(), "nothing is asked before Start");
        let (response, results) = call("Start", session);
        assert_eq!(response, RESPONSE_OK);
        let streams: Vec<(u32, HashMap<String, OwnedValue>)> =
            results["streams"].try_clone().unwrap().try_into().unwrap();
        assert_eq!(streams[0].0, 42);
        assert_eq!(asked(), [true]);

        // Closing the session ends the share.
        app.call_method(
            Some(name.as_str()),
            session,
            Some("org.freedesktop.impl.portal.Session"),
            "Close",
            &(),
        )
        .unwrap();
        assert_eq!(asked(), [true, false]);

        // The person says no: no node, a cancelled request, and the host is told to stop.
        *host.screen.lock().unwrap() = None;
        let second = "/org/freedesktop/portal/desktop/session/app/s2";
        assert_eq!(call("CreateSession", second).0, RESPONSE_OK);
        assert_eq!(call("Start", second).0, RESPONSE_CANCELLED);
        assert_eq!(asked(), [true, false, true, false]);
    }
}
