//! The ScreenCast portal backend (`org.freedesktop.impl.portal.ScreenCast`): a Linux app shares the
//! Android screen.
//!
//! In a meeting or a recorder, "share screen" goes to xdg-desktop-portal, which asks a backend for
//! a PipeWire video node. Where no desktop's own backend serves it (an app shown on its own has no
//! shell to capture), droidc's does: `Start` sends the host `screen-share {on: true}`; the host
//! asks the person with Android's own "share your screen" question and, on a yes, runs
//! `droidc camera-in --screen`, whose node ([`NODE`]) this then hands to the app. No node within
//! [`WAIT`] (the person said no, or the host doesn't share screens) is a cancelled request.
//! Closing the last session sends `screen-share {on: false}`.
//!
//! There is one source, the whole screen as Android shares it; windows, cursor modes and restore
//! tokens are not offered. droidc sets a preference for this interface in `portals.conf` only where no
//! other backend has it, so a desktop's own (GNOME's, KDE's), which shares the Linux desktop itself,
//! stays in charge where there is one.

use crate::host_link::{GuestMsg, SendLine};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

pub const INTERFACE: &str = "org.freedesktop.impl.portal.ScreenCast";
/// `node.name` of the screen's video source (`droidc camera-in --screen`).
pub const NODE: &str = "selkie-screen";
/// How long the host has to bring the node up, the person's answer included.
pub const WAIT: Duration = Duration::from_secs(60);
const RESPONSE_OK: u32 = 0;
const RESPONSE_CANCELLED: u32 = 1;
const RESPONSE_OTHER: u32 = 2;
/// `MONITOR` in the portal's source types.
const SOURCE_MONITOR: u32 = 1;
/// `Hidden` and `Embedded` cursor modes: whichever Android draws is what the app gets.
const CURSOR_MODES: u32 = 1 | 2;

/// The screen node's PipeWire id, when it is up.
pub type Find = Arc<dyn Fn() -> Option<u32> + Send + Sync>;

/// Looks the node up with `pw-dump`.
#[must_use]
pub fn find_node() -> Option<u32> {
    crate::audio::node_id(&crate::audio::dump().ok()?, NODE)
}

pub struct Portal {
    pub send: SendLine,
    pub find: Find,
    pub wait: Duration,
    /// Sessions that were started and not yet closed.
    pub sharing: Arc<Mutex<HashSet<String>>>,
}

impl Portal {
    #[must_use]
    pub fn new(send: SendLine) -> Portal {
        Portal {
            send,
            find: Arc::new(find_node),
            wait: WAIT,
            sharing: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

/// Stops sharing for `session`; tells the host when it was the last one.
fn stop(send: &SendLine, sharing: &Mutex<HashSet<String>>, session: &str) {
    let last = {
        let mut s = sharing.lock().unwrap_or_else(|e| e.into_inner());
        s.remove(session) && s.is_empty()
    };
    if last {
        if let Err(e) = send(&GuestMsg::ScreenShare { on: false }) {
            eprintln!("host-link: screen share: {e}");
        }
    }
}

/// The portal's session object: closing it ends the share.
struct Session {
    path: String,
    send: SendLine,
    sharing: Arc<Mutex<HashSet<String>>>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl Session {
    async fn close(&self, #[zbus(object_server)] server: &zbus::ObjectServer) {
        stop(&self.send, &self.sharing, &self.path);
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
            send: self.send.clone(),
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
            if let Err(e) = (self.send)(&GuestMsg::ScreenShare { on: true }) {
                eprintln!("host-link: screen share: {e}");
                stop(&self.send, &self.sharing, &session);
                return (RESPONSE_OTHER, HashMap::new());
            }
        }
        let deadline = Instant::now() + self.wait;
        let node = loop {
            if let Some(id) = (self.find)() {
                break Some(id);
            }
            if Instant::now() >= deadline {
                break None;
            }
            async_io::Timer::after(Duration::from_millis(500).min(self.wait)).await;
        };
        let Some(node) = node else {
            stop(&self.send, &self.sharing, &session);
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
        let sent = Arc::new(Mutex::new(Vec::<bool>::new()));
        let send: SendLine = {
            let s = sent.clone();
            Arc::new(move |m: &GuestMsg| {
                if let GuestMsg::ScreenShare { on } = m {
                    s.lock().unwrap().push(*on);
                }
                Ok(())
            })
        };
        // The node comes up once the host was asked, unless the test says the person refused.
        let refused = Arc::new(Mutex::new(false));
        let find: Find = {
            let (s, r) = (sent.clone(), refused.clone());
            Arc::new(move || {
                (s.lock().unwrap().last() == Some(&true) && !*r.lock().unwrap()).then_some(42)
            })
        };
        let server = conn(addr.trim());
        let portal = Portal {
            send,
            find,
            wait: Duration::from_millis(300),
            sharing: Arc::new(Mutex::new(HashSet::new())),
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
        assert!(
            sent.lock().unwrap().is_empty(),
            "nothing is asked before Start"
        );
        let (response, results) = call("Start", session);
        assert_eq!(response, RESPONSE_OK);
        let streams: Vec<(u32, HashMap<String, OwnedValue>)> =
            results["streams"].try_clone().unwrap().try_into().unwrap();
        assert_eq!(streams[0].0, 42);
        assert_eq!(*sent.lock().unwrap(), [true]);

        // Closing the session ends the share.
        app.call_method(
            Some(name.as_str()),
            session,
            Some("org.freedesktop.impl.portal.Session"),
            "Close",
            &(),
        )
        .unwrap();
        assert_eq!(*sent.lock().unwrap(), [true, false]);

        // The person says no: no node, a cancelled request, and the host is told to stop.
        *refused.lock().unwrap() = true;
        let second = "/org/freedesktop/portal/desktop/session/app/s2";
        assert_eq!(call("CreateSession", second).0, RESPONSE_OK);
        assert_eq!(call("Start", second).0, RESPONSE_CANCELLED);
        assert_eq!(*sent.lock().unwrap(), [true, false, true, false]);
    }
}
