//! A stand-in for GeoClue on the container's system bus, fed by the host's location files.
//!
//! There is no GeoClue in the guest that could find anything: no Wi-Fi scan, no modem, no GPS. The
//! host (Selkie) writes the phone's location to `/run/android/location` (`latitude`, `longitude`,
//! `accuracy`) once the person allows it, and `unknown` otherwise. `droidc host-link` serves
//! `org.freedesktop.GeoClue2` from those files, so GNOME Maps, Weather and the shell's automatic time
//! zone and night light get a position the usual way.
//!
//! A client is made with `GetClient` or `CreateClient`, and once it calls `Start` the files are read
//! every [`POLL`]: a first fix, or one that moved by the client's `DistanceThreshold`, becomes a new
//! `Location` object and a `LocationUpdated` signal. There is no agent and no per-app question here:
//! the person's answer is the host's, and without it there is simply no fix. A client goes when it is
//! deleted or its owner leaves the bus. A real GeoClue that owns the name is left in charge.

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zbus::zvariant::{ObjectPath, OwnedObjectPath};

pub const NAME: &str = "org.freedesktop.GeoClue2";
pub const MANAGER_PATH: &str = "/org/freedesktop/GeoClue2/Manager";
pub const CLIENT_INTERFACE: &str = "org.freedesktop.GeoClue2.Client";
/// Where the host writes the location (Selkie's `/run/android` state files).
pub const FILES: &str = "/run/android/location";
/// How often an active client's files are read again.
pub const POLL: Duration = Duration::from_secs(5);
/// GeoClue's `GCLUE_ACCURACY_LEVEL_EXACT`.
const EXACT: u32 = 8;
/// What GeoClue gives for an altitude it doesn't know.
const NO_ALTITUDE: f64 = -f64::MAX;

/// A position read from the host's files.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fix {
    pub latitude: f64,
    pub longitude: f64,
    /// Metres.
    pub accuracy: f64,
}

/// The fix in `dir`, or `None` while the host has none to give (`unknown`, or no files at all).
pub fn read_fix(dir: &Path) -> Option<Fix> {
    let num = |name: &str| -> Option<f64> {
        let text = std::fs::read_to_string(dir.join(name)).ok()?;
        text.trim().parse::<f64>().ok().filter(|v| v.is_finite())
    };
    let (latitude, longitude) = (num("latitude")?, num("longitude")?);
    if !(-90.0..=90.0).contains(&latitude) || !(-180.0..=180.0).contains(&longitude) {
        return None;
    }
    Some(Fix {
        latitude,
        longitude,
        accuracy: num("accuracy").filter(|a| *a >= 0.0).unwrap_or(0.0),
    })
}

/// Metres between two fixes, near enough for a threshold (equirectangular).
pub fn distance(a: &Fix, b: &Fix) -> f64 {
    const EARTH: f64 = 6_371_000.0;
    let (la, lb) = (a.latitude.to_radians(), b.latitude.to_radians());
    let x = (b.longitude - a.longitude).to_radians() * ((la + lb) / 2.0).cos();
    let y = lb - la;
    (x * x + y * y).sqrt() * EARTH
}

/// Whether `new` is worth a `LocationUpdated` after `old`, for a client's `DistanceThreshold`.
pub fn moved(old: Option<&Fix>, new: &Fix, threshold: u32) -> bool {
    match old {
        None => true,
        Some(o) if o == new => false,
        Some(o) => threshold == 0 || distance(o, new) >= f64::from(threshold),
    }
}

#[derive(Debug, Default)]
struct ClientState {
    owner: String,
    active: bool,
    distance_threshold: u32,
    time_threshold: u32,
    desktop_id: String,
    requested_accuracy: u32,
    fix: Option<Fix>,
    /// The current `Location` object, and how many this client has had.
    location: Option<String>,
    locations: u32,
}

struct Inner {
    dir: PathBuf,
    next: u32,
    clients: HashMap<String, Arc<Mutex<ClientState>>>,
}

type Shared = Arc<Mutex<Inner>>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn no_path() -> OwnedObjectPath {
    ObjectPath::from_static_str_unchecked("/").into()
}

fn owned(path: &str) -> OwnedObjectPath {
    ObjectPath::try_from(path.to_string())
        .map(Into::into)
        .unwrap_or_else(|_| no_path())
}

struct Location {
    fix: Fix,
    /// Seconds and microseconds since the epoch.
    at: (u64, u64),
}

#[zbus::interface(name = "org.freedesktop.GeoClue2.Location")]
impl Location {
    #[zbus(property)]
    fn latitude(&self) -> f64 {
        self.fix.latitude
    }
    #[zbus(property)]
    fn longitude(&self) -> f64 {
        self.fix.longitude
    }
    #[zbus(property)]
    fn accuracy(&self) -> f64 {
        self.fix.accuracy
    }
    #[zbus(property)]
    fn altitude(&self) -> f64 {
        NO_ALTITUDE
    }
    #[zbus(property)]
    fn speed(&self) -> f64 {
        -1.0
    }
    #[zbus(property)]
    fn heading(&self) -> f64 {
        -1.0
    }
    #[zbus(property)]
    fn description(&self) -> String {
        String::new()
    }
    #[zbus(property)]
    fn timestamp(&self) -> (u64, u64) {
        self.at
    }
}

/// Reads the files for one client and, when the fix is news to it, serves a new `Location` and
/// announces it.
async fn refresh(
    conn: &zbus::Connection,
    dir: &Path,
    path: &str,
    client: &Arc<Mutex<ClientState>>,
) {
    let Some(fix) = read_fix(dir) else { return };
    let (old, new) = {
        let mut c = lock(client);
        if !c.active || !moved(c.fix.as_ref(), &fix, c.distance_threshold) {
            return;
        }
        c.locations += 1;
        let new = format!("{path}/Location/{}", c.locations);
        c.fix = Some(fix);
        (c.location.replace(new.clone()), new)
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let at = (now.as_secs(), u64::from(now.subsec_micros()));
    let server = conn.object_server();
    if server.at(new.as_str(), Location { fix, at }).await.is_err() {
        return;
    }
    let old_path = old.as_deref().map(owned).unwrap_or_else(no_path);
    let _ = conn
        .emit_signal(
            None::<&str>,
            path,
            CLIENT_INTERFACE,
            "LocationUpdated",
            &(old_path, owned(&new)),
        )
        .await;
    if let Some(old) = old {
        let _ = server.remove::<Location, _>(old.as_str()).await;
    }
}

struct Client {
    path: String,
    dir: PathBuf,
    state: Arc<Mutex<ClientState>>,
}

#[zbus::interface(name = "org.freedesktop.GeoClue2.Client")]
impl Client {
    async fn start(&self, #[zbus(connection)] conn: &zbus::Connection) {
        lock(&self.state).active = true;
        refresh(conn, &self.dir, &self.path, &self.state).await;
    }

    fn stop(&self) {
        lock(&self.state).active = false;
    }

    #[zbus(property)]
    fn location(&self) -> OwnedObjectPath {
        lock(&self.state)
            .location
            .as_deref()
            .map(owned)
            .unwrap_or_else(no_path)
    }

    #[zbus(property)]
    fn active(&self) -> bool {
        lock(&self.state).active
    }

    #[zbus(property)]
    fn distance_threshold(&self) -> u32 {
        lock(&self.state).distance_threshold
    }
    #[zbus(property)]
    fn set_distance_threshold(&self, metres: u32) {
        lock(&self.state).distance_threshold = metres;
    }

    #[zbus(property)]
    fn time_threshold(&self) -> u32 {
        lock(&self.state).time_threshold
    }
    #[zbus(property)]
    fn set_time_threshold(&self, seconds: u32) {
        lock(&self.state).time_threshold = seconds;
    }

    #[zbus(property)]
    fn desktop_id(&self) -> String {
        lock(&self.state).desktop_id.clone()
    }
    #[zbus(property)]
    fn set_desktop_id(&self, id: String) {
        lock(&self.state).desktop_id = id;
    }

    #[zbus(property)]
    fn requested_accuracy_level(&self) -> u32 {
        lock(&self.state).requested_accuracy
    }
    #[zbus(property)]
    fn set_requested_accuracy_level(&self, level: u32) {
        lock(&self.state).requested_accuracy = level;
    }
}

struct Manager {
    shared: Shared,
}

impl Manager {
    async fn new_client(
        &self,
        server: &zbus::ObjectServer,
        owner: String,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let (path, dir, state) = {
            let mut s = lock(&self.shared);
            s.next += 1;
            let path = format!("/org/freedesktop/GeoClue2/Client/{}", s.next);
            let state = Arc::new(Mutex::new(ClientState {
                owner,
                requested_accuracy: EXACT,
                ..ClientState::default()
            }));
            s.clients.insert(path.clone(), state.clone());
            (path, s.dir.clone(), state)
        };
        let client = Client {
            path: path.clone(),
            dir,
            state,
        };
        crate::dbus_properties::serve_at(server, path.as_str(), client)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        Ok(owned(&path))
    }
}

/// Takes `path`'s client and its location off the bus.
async fn remove_client(server: &zbus::ObjectServer, shared: &Shared, path: &str) {
    let Some(state) = lock(shared).clients.remove(path) else {
        return;
    };
    let location = lock(&state).location.take();
    if let Some(l) = location {
        let _ = server.remove::<Location, _>(l.as_str()).await;
    }
    let _ = server.remove::<Client, _>(path).await;
}

#[zbus::interface(name = "org.freedesktop.GeoClue2.Manager")]
impl Manager {
    /// The caller's client: the one it already has, or a new one.
    async fn get_client(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let owner = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        let mine = lock(&self.shared)
            .clients
            .iter()
            .find(|(_, c)| lock(c).owner == owner)
            .map(|(p, _)| p.clone());
        match mine {
            Some(p) => Ok(owned(&p)),
            None => self.new_client(server, owner).await,
        }
    }

    async fn create_client(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let owner = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        self.new_client(server, owner).await
    }

    /// Only the client's own owner may delete it.
    async fn delete_client(
        &self,
        client: OwnedObjectPath,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> zbus::fdo::Result<()> {
        let owner = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        let theirs = lock(&self.shared)
            .clients
            .get(client.as_str())
            .is_some_and(|c| lock(c).owner == owner);
        if !theirs {
            return Err(zbus::fdo::Error::AccessDenied("not your client".into()));
        }
        remove_client(server, &self.shared, client.as_str()).await;
        Ok(())
    }

    /// Agents ask the person on a desktop; here the host already did.
    fn add_agent(&self, _id: &str) {}

    #[zbus(property)]
    fn in_use(&self) -> bool {
        lock(&self.shared).clients.values().any(|c| lock(c).active)
    }

    #[zbus(property)]
    fn available_accuracy_level(&self) -> u32 {
        EXACT
    }
}

/// The stand-in on a bus. It serves while this is kept.
pub struct Server {
    conn: zbus::blocking::Connection,
    shared: Shared,
}

impl Server {
    /// Serves GeoClue on `conn` from the files in `dir`, unless another service owns the name.
    pub fn serve(conn: zbus::blocking::Connection, dir: PathBuf) -> Result<Server> {
        let ctx = |e: zbus::Error| Error::internal(format!("system bus: {e}"));
        let shared: Shared = Arc::new(Mutex::new(Inner {
            dir,
            next: 0,
            clients: HashMap::new(),
        }));
        let os = conn.object_server();
        crate::dbus_properties::at(
            &os,
            MANAGER_PATH,
            Manager {
                shared: shared.clone(),
            },
        )
        .map_err(ctx)?;
        drop(os);
        use zbus::fdo::RequestNameFlags as F;
        match conn.request_name_with_flags(NAME, F::DoNotQueue.into()) {
            Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => {}
            Ok(_) => {
                return Err(Error::new(
                    crate::error::ErrorKind::Locked,
                    format!("{NAME} is owned by another service"),
                ))
            }
            Err(e) => return Err(ctx(e)),
        }
        watch_owners(&conn, shared.clone());
        let server = Server { conn, shared };
        server.poll_in_background();
        Ok(server)
    }

    /// Reads the files again for every active client, as the background thread does every [`POLL`].
    pub fn refresh(&self) {
        refresh_all(&self.conn, &self.shared);
    }

    fn poll_in_background(&self) {
        let (conn, shared) = (self.conn.clone(), Arc::downgrade(&self.shared));
        std::thread::spawn(move || loop {
            std::thread::sleep(POLL);
            let Some(shared) = shared.upgrade() else {
                return;
            };
            refresh_all(&conn, &shared);
        });
    }
}

fn refresh_all(conn: &zbus::blocking::Connection, shared: &Shared) {
    let (dir, clients): (PathBuf, Vec<_>) = {
        let s = lock(shared);
        let active = s
            .clients
            .iter()
            .filter(|(_, c)| lock(c).active)
            .map(|(p, c)| (p.clone(), c.clone()))
            .collect();
        (s.dir.clone(), active)
    };
    for (path, client) in clients {
        zbus::block_on(refresh(conn.inner(), &dir, &path, &client));
    }
}

/// Removes a client when its owner leaves the bus, so a closed app doesn't keep location in use.
fn watch_owners(conn: &zbus::blocking::Connection, shared: Shared) {
    let Ok(proxy) = zbus::blocking::fdo::DBusProxy::new(conn) else {
        return;
    };
    let Ok(changes) = proxy.receive_name_owner_changed() else {
        return;
    };
    let conn = conn.clone();
    std::thread::spawn(move || {
        for change in changes {
            let Ok(args) = change.args() else { continue };
            let name = args.name().to_string();
            if !name.starts_with(':') || args.new_owner().is_some() {
                continue;
            }
            let gone: Vec<String> = lock(&shared)
                .clients
                .iter()
                .filter(|(_, c)| lock(c).owner == name)
                .map(|(p, _)| p.clone())
                .collect();
            for path in gone {
                zbus::block_on(remove_client(conn.object_server().inner(), &shared, &path));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::OwnedValue;

    fn write(dir: &Path, lat: &str, lon: &str, acc: &str) {
        std::fs::write(dir.join("latitude"), lat).unwrap();
        std::fs::write(dir.join("longitude"), lon).unwrap();
        std::fs::write(dir.join("accuracy"), acc).unwrap();
    }

    #[test]
    fn a_fix_needs_both_coordinates_in_range() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read_fix(tmp.path()), None, "no files");
        write(tmp.path(), "unknown\n", "unknown\n", "unknown\n");
        assert_eq!(read_fix(tmp.path()), None);
        write(tmp.path(), "40.76078\n", "-111.89105\n", "12\n");
        assert_eq!(
            read_fix(tmp.path()),
            Some(Fix {
                latitude: 40.76078,
                longitude: -111.89105,
                accuracy: 12.0
            })
        );
        write(tmp.path(), "40.7", "-111.8", "unknown");
        assert_eq!(read_fix(tmp.path()).unwrap().accuracy, 0.0);
        write(tmp.path(), "91", "0", "1");
        assert_eq!(read_fix(tmp.path()), None);
        write(tmp.path(), "NaN", "0", "1");
        assert_eq!(read_fix(tmp.path()), None);
    }

    #[test]
    fn a_fix_is_news_when_it_is_the_first_or_moved_past_the_threshold() {
        let a = Fix {
            latitude: 40.0,
            longitude: -111.0,
            accuracy: 5.0,
        };
        // About 111 m north.
        let b = Fix {
            latitude: 40.001,
            ..a
        };
        assert!(
            (distance(&a, &b) - 111.2).abs() < 1.0,
            "{}",
            distance(&a, &b)
        );
        assert!(moved(None, &a, 1000));
        assert!(!moved(Some(&a), &a, 0));
        assert!(moved(Some(&a), &b, 0));
        assert!(moved(Some(&a), &b, 100));
        assert!(!moved(Some(&a), &b, 500));
    }

    #[test]
    fn serves_a_location_on_a_bus() {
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
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "unknown", "unknown", "unknown");
        let server = Server::serve(conn(addr.trim()), tmp.path().into()).unwrap();
        assert!(
            Server::serve(conn(addr.trim()), tmp.path().into()).is_err(),
            "the name is taken"
        );

        let app = conn(addr.trim());
        let manager = "org.freedesktop.GeoClue2.Manager";
        let client: OwnedObjectPath = app
            .call_method(Some(NAME), MANAGER_PATH, Some(manager), "GetClient", &())
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        let again: OwnedObjectPath = app
            .call_method(Some(NAME), MANAGER_PATH, Some(manager), "GetClient", &())
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(client, again, "one client per caller");
        let props = "org.freedesktop.DBus.Properties";
        let get = |path: &str, iface: &str, prop: &str| -> OwnedValue {
            app.call_method(Some(NAME), path, Some(props), "Get", &(iface, prop))
                .unwrap()
                .body()
                .deserialize()
                .unwrap()
        };
        let location = |path: &str| -> String {
            OwnedObjectPath::try_from(get(path, CLIENT_INTERFACE, "Location"))
                .unwrap()
                .to_string()
        };

        // Started with nothing to give: no location, and nothing fails.
        app.call_method(
            Some(NAME),
            client.as_str(),
            Some(CLIENT_INTERFACE),
            "Start",
            &(),
        )
        .unwrap();
        assert_eq!(location(client.as_str()), "/");
        assert!(bool::try_from(get(MANAGER_PATH, manager, "InUse")).unwrap());

        // The host has a fix: the next read serves it.
        write(tmp.path(), "40.76078", "-111.89105", "12");
        server.refresh();
        let first = location(client.as_str());
        assert!(first.starts_with(client.as_str()), "{first}");
        let loc = "org.freedesktop.GeoClue2.Location";
        assert_eq!(
            f64::try_from(get(&first, loc, "Latitude")).unwrap(),
            40.76078
        );
        assert_eq!(
            f64::try_from(get(&first, loc, "Longitude")).unwrap(),
            -111.89105
        );
        assert_eq!(f64::try_from(get(&first, loc, "Accuracy")).unwrap(), 12.0);

        // The same fix is not news; a new one replaces the location object.
        server.refresh();
        assert_eq!(location(client.as_str()), first);
        write(tmp.path(), "40.77", "-111.89105", "12");
        server.refresh();
        let second = location(client.as_str());
        assert_ne!(second, first);
        assert!(app
            .call_method(
                Some(NAME),
                first.as_str(),
                Some(props),
                "Get",
                &(loc, "Latitude")
            )
            .is_err());

        // Another caller can't delete it; stopping ends updates; its owner leaving removes it.
        let other = conn(addr.trim());
        assert!(other
            .call_method(
                Some(NAME),
                MANAGER_PATH,
                Some(manager),
                "DeleteClient",
                &(&client,)
            )
            .is_err());
        app.call_method(
            Some(NAME),
            client.as_str(),
            Some(CLIENT_INTERFACE),
            "Stop",
            &(),
        )
        .unwrap();
        write(tmp.path(), "41", "-111.89105", "12");
        server.refresh();
        assert_eq!(location(client.as_str()), second);
        drop(app);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let gone = || {
            other
                .call_method(
                    Some(NAME),
                    client.as_str(),
                    Some(props),
                    "Get",
                    &(CLIENT_INTERFACE, "Active"),
                )
                .is_err()
        };
        while !gone() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(gone(), "the client went with its owner");
    }
}
