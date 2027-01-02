//! The Inhibit portal: an app that plays a video keeps Android's screen on.
//!
//! An app asks to hold something off: the session going idle, suspending, ending, or another user taking
//! over. Only the first has something behind it here, the host keeping its screen on
//! ([`Request::KeepAwake`]); the others are accepted and do nothing, since Android asks nobody. What is
//! held ends when the app closes its request or goes, which the frontend tells, or when the frontend
//! itself goes.
//!
//! An app can also watch the session: whether the "screensaver" is on, which is Android's lock screen or
//! a screen that is off ([`crate::Backend::set_locked`]).

use crate::host::{Host, Request};
use crate::OBJECT_PATH;
use futures_lite::StreamExt;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

pub const INTERFACE: &str = "org.freedesktop.impl.portal.Inhibit";
/// The portal's flag for the session going idle.
const IDLE: u32 = 8;
const RESPONSE_OK: u32 = 0;
const RESPONSE_OTHER: u32 = 2;
/// The session goes on. droidc ends it without asking anyone.
const RUNNING: u32 = 1;
/// The frontend knows a monitor only once it has the reply, so its first state waits a little.
const FIRST_STATE: Duration = Duration::from_millis(100);

#[derive(Default)]
struct State {
    /// What holds the screen on: request handles, each with the bus name that asked.
    held: HashMap<String, String>,
    /// The sessions that watch.
    monitors: HashSet<String>,
    locked: bool,
}

/// What is held and who watches, for the portal's objects to share.
pub(crate) struct Inhibitors {
    host: Arc<dyn Host>,
    state: Mutex<State>,
}

impl Inhibitors {
    pub(crate) fn new(host: Arc<dyn Host>) -> Arc<Inhibitors> {
        Arc::new(Inhibitors {
            host,
            state: Mutex::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes what is held, and tells the host when the first comes or the last goes.
    fn change(&self, f: impl FnOnce(&mut HashMap<String, String>)) {
        let mut state = self.state();
        let before = !state.held.is_empty();
        f(&mut state.held);
        let on = !state.held.is_empty();
        // Said under the lock, so the last word is the right one.
        if on != before {
            if let Err(e) = self.host.request(Request::KeepAwake { on }) {
                eprintln!("portal: warn: keep awake: {e}");
            }
        }
    }

    /// The host is locked or its screen is off, or not any more. Returns who watches, if that is news.
    pub(crate) fn set_locked(&self, locked: bool) -> Vec<String> {
        let mut state = self.state();
        if std::mem::replace(&mut state.locked, locked) == locked {
            return Vec::new();
        }
        state.monitors.iter().cloned().collect()
    }
}

/// `StateChanged`'s body for the monitor at `session`.
pub(crate) fn state_body(
    session: &str,
    locked: bool,
) -> Option<(ObjectPath<'_>, HashMap<&'static str, Value<'static>>)> {
    let state = HashMap::from([
        ("screensaver-active", Value::from(locked)),
        ("session-state", Value::from(RUNNING)),
    ]);
    Some((ObjectPath::try_from(session).ok()?, state))
}

pub(crate) struct Portal {
    inhibitors: Arc<Inhibitors>,
}

impl Portal {
    pub(crate) fn new(inhibitors: Arc<Inhibitors>) -> Portal {
        Portal { inhibitors }
    }
}

/// Lets go of what `name` holds once it has left the bus.
async fn forget_when_gone(
    conn: zbus::Connection,
    name: String,
    inhibitors: Arc<Inhibitors>,
) -> zbus::Result<()> {
    let bus = zbus::fdo::DBusProxy::new(&conn).await?;
    let mut left = bus
        .receive_name_owner_changed_with_args(&[(0, name.as_str()), (2, "")])
        .await?;
    // It may have gone before this listened.
    let id = zbus::names::BusName::try_from(name.as_str())?;
    if bus.name_has_owner(id).await? {
        left.next().await;
    }
    inhibitors.change(|held| held.retain(|_, by| *by != name));
    Ok(())
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Inhibit")]
impl Portal {
    #[allow(clippy::too_many_arguments)] // the portal's own
    async fn inhibit(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        handle: OwnedObjectPath,
        _app_id: String,
        _window: String,
        flags: u32,
        _options: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<()> {
        if flags & IDLE == 0 {
            return Ok(());
        }
        let handle = handle.to_string();
        let held = Held {
            handle: handle.clone(),
            inhibitors: Arc::clone(&self.inhibitors),
        };
        // Without it the app could never let go.
        server.at(handle.as_str(), held).await?;
        let by = header.sender().map(ToString::to_string).unwrap_or_default();
        let known = self.inhibitors.state().held.values().any(|b| *b == by);
        self.inhibitors.change(|held| {
            held.insert(handle, by.clone());
        });
        if !known {
            let gone = forget_when_gone(conn.clone(), by, Arc::clone(&self.inhibitors));
            conn.executor().spawn(gone, "portal inhibit").detach();
        }
        Ok(())
    }

    async fn create_monitor(
        &self,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _window: String,
    ) -> u32 {
        let session = session_handle.to_string();
        let monitor = Monitor {
            session: session.clone(),
            inhibitors: Arc::clone(&self.inhibitors),
        };
        if !matches!(server.at(session.as_str(), monitor).await, Ok(true)) {
            return RESPONSE_OTHER;
        }
        self.inhibitors.state().monitors.insert(session.clone());
        let (executor, conn) = (conn, conn.clone());
        let inhibitors = Arc::clone(&self.inhibitors);
        let first = async move {
            async_io::Timer::after(FIRST_STATE).await;
            let locked = inhibitors.state().locked;
            if let Some((path, state)) = state_body(&session, locked) {
                let emitter = SignalEmitter::new(&conn, OBJECT_PATH)?;
                Portal::state_changed(&emitter, path, state).await?;
            }
            zbus::Result::Ok(())
        };
        executor.executor().spawn(first, "portal monitor").detach();
        RESPONSE_OK
    }

    /// The session never asks whether it may end.
    fn query_end_response(&self, _session_handle: OwnedObjectPath) {}

    #[zbus(signal)]
    async fn state_changed(
        emitter: &SignalEmitter<'_>,
        session_handle: ObjectPath<'_>,
        state: HashMap<&str, Value<'_>>,
    ) -> zbus::Result<()>;
}

/// An app's hold on the screen, which the frontend closes when the app lets go or is gone.
struct Held {
    handle: String,
    inhibitors: Arc<Inhibitors>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl Held {
    async fn close(&self, #[zbus(object_server)] server: &zbus::ObjectServer) {
        self.inhibitors.change(|held| {
            held.remove(&self.handle);
        });
        let _ = server.remove::<Held, _>(self.handle.as_str()).await;
    }
}

/// An app that watches the session.
struct Monitor {
    session: String,
    inhibitors: Arc<Inhibitors>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl Monitor {
    async fn close(&self, #[zbus(object_server)] server: &zbus::ObjectServer) {
        self.inhibitors.state().monitors.remove(&self.session);
        let _ = server.remove::<Monitor, _>(self.session.as_str()).await;
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}
