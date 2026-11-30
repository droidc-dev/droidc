//! A stand-in for `iio-sensor-proxy` on the container's system bus, fed by Android's sensors.
//!
//! There are no IIO devices in the guest, so GNOME, Phosh and apps asking `net.hadess.SensorProxy`
//! for the orientation, the light level or the proximity sensor find nothing. `droidc host-link`
//! serves it with what the host's `sensors` lines say:
//!
//! - **orientation** (`normal`, `bottom-up`, `left-up`, `right-up` or `undefined`): the host sends it
//!   relative to the screen as Android shows it, not to the device. Android already rotates the
//!   desktop's window, and the guest's output follows its size, so a desktop that also rotated for
//!   the device's own orientation would turn twice. Read this way it says `normal` while Android's
//!   rotation follows the device.
//! - **light** in lux, and **proximity** (near or not).
//!
//! A sensor counts as present once a line says so (`has_accelerometer`, `has_light`,
//! `has_proximity`). Clients claim a sensor before they read it (`ClaimAccelerometer` and so on), as
//! with the real proxy; when the first claim on a sensor comes or the last one goes (released, or its
//! client left the bus), the link sends the host a `sensors-wanted` line, so Android's sensor is only
//! listened to while something in the guest reads it. There is no compass. A real
//! `iio-sensor-proxy` that owns the name is left in charge.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

pub const NAME: &str = "net.hadess.SensorProxy";
pub const PATH: &str = "/net/hadess/SensorProxy";
pub const COMPASS_PATH: &str = "/net/hadess/SensorProxy/Compass";
/// The orientations iio-sensor-proxy reports.
pub const ORIENTATIONS: [&str; 5] = ["undefined", "normal", "bottom-up", "left-up", "right-up"];

/// One `sensors` line from the host. Every field is optional: the host sends what changed.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Reading {
    pub has_accelerometer: Option<bool>,
    /// One of [`ORIENTATIONS`], relative to the screen as Android shows it.
    pub orientation: Option<String>,
    pub has_light: Option<bool>,
    /// Ambient light in lux.
    pub light: Option<f64>,
    pub has_proximity: Option<bool>,
    pub proximity_near: Option<bool>,
}

/// The sensors something in the guest has claimed: the host listens to these.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Wanted {
    pub accelerometer: bool,
    pub light: bool,
    pub proximity: bool,
}

/// A sensor clients claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Sensor {
    Accelerometer,
    Light,
    Proximity,
}

/// What is served, and who claimed what.
#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub has_accelerometer: bool,
    pub orientation: String,
    pub has_light: bool,
    pub light: f64,
    pub has_proximity: bool,
    pub proximity_near: bool,
    /// Each sensor's claimants, by unique bus name.
    pub claims: BTreeMap<Sensor, BTreeSet<String>>,
}

impl Default for State {
    fn default() -> Self {
        State {
            has_accelerometer: false,
            orientation: "undefined".into(),
            has_light: false,
            light: 0.0,
            has_proximity: false,
            proximity_near: false,
            claims: BTreeMap::new(),
        }
    }
}

/// Properties of the SensorProxy interface that a reading changed, by D-Bus name.
pub type Changed = Vec<&'static str>;

impl State {
    /// Takes a reading. Returns the properties that changed.
    pub fn apply(&mut self, r: &Reading) -> Changed {
        let mut changed = Vec::new();
        let mut set = |field: &mut bool, v: Option<bool>, name: &'static str| {
            if let Some(v) = v.filter(|v| v != field) {
                *field = v;
                changed.push(name);
            }
        };
        set(
            &mut self.has_accelerometer,
            r.has_accelerometer,
            "HasAccelerometer",
        );
        set(&mut self.has_light, r.has_light, "HasAmbientLight");
        set(&mut self.has_proximity, r.has_proximity, "HasProximity");
        set(&mut self.proximity_near, r.proximity_near, "ProximityNear");
        if let Some(o) = r.orientation.as_deref() {
            let o = if ORIENTATIONS.contains(&o) {
                o
            } else {
                "undefined"
            };
            if o != self.orientation {
                self.orientation = o.to_string();
                changed.push("AccelerometerOrientation");
            }
        }
        if let Some(l) = r.light.filter(|l| l.is_finite() && *l >= 0.0) {
            if (l - self.light).abs() > f64::EPSILON {
                self.light = l;
                changed.push("LightLevel");
            }
        }
        changed
    }

    #[must_use]
    pub fn wanted(&self) -> Wanted {
        let any = |s| self.claims.get(&s).is_some_and(|c| !c.is_empty());
        Wanted {
            accelerometer: any(Sensor::Accelerometer),
            light: any(Sensor::Light),
            proximity: any(Sensor::Proximity),
        }
    }

    pub fn claim(&mut self, s: Sensor, sender: &str) {
        self.claims.entry(s).or_default().insert(sender.to_string());
    }

    pub fn release(&mut self, s: Sensor, sender: &str) {
        if let Some(c) = self.claims.get_mut(&s) {
            c.remove(sender);
        }
    }

    /// Drops every claim of a client that left the bus.
    pub fn release_all_of(&mut self, sender: &str) {
        for c in self.claims.values_mut() {
            c.remove(sender);
        }
    }
}

type Shared = Arc<Mutex<State>>;
/// Tells the host which sensors to listen to.
pub type Notify = Arc<dyn Fn(Wanted) + Send + Sync>;

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, State> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs `f` on the state and tells the host if the wanted sensors changed.
fn with_claims(state: &Shared, notify: &Notify, f: impl FnOnce(&mut State)) {
    let (before, after) = {
        let mut s = lock(state);
        let before = s.wanted();
        f(&mut s);
        (before, s.wanted())
    };
    if before != after {
        notify(after);
    }
}

struct Proxy {
    state: Shared,
    notify: Notify,
}

impl Proxy {
    fn claim(&self, s: Sensor, hdr: &zbus::message::Header<'_>) {
        let sender = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        with_claims(&self.state, &self.notify, |st| st.claim(s, &sender));
    }

    fn release(&self, s: Sensor, hdr: &zbus::message::Header<'_>) {
        let sender = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        with_claims(&self.state, &self.notify, |st| st.release(s, &sender));
    }
}

#[zbus::interface(name = "net.hadess.SensorProxy")]
impl Proxy {
    fn claim_accelerometer(&self, #[zbus(header)] hdr: zbus::message::Header<'_>) {
        self.claim(Sensor::Accelerometer, &hdr);
    }

    fn release_accelerometer(&self, #[zbus(header)] hdr: zbus::message::Header<'_>) {
        self.release(Sensor::Accelerometer, &hdr);
    }

    fn claim_light(&self, #[zbus(header)] hdr: zbus::message::Header<'_>) {
        self.claim(Sensor::Light, &hdr);
    }

    fn release_light(&self, #[zbus(header)] hdr: zbus::message::Header<'_>) {
        self.release(Sensor::Light, &hdr);
    }

    fn claim_proximity(&self, #[zbus(header)] hdr: zbus::message::Header<'_>) {
        self.claim(Sensor::Proximity, &hdr);
    }

    fn release_proximity(&self, #[zbus(header)] hdr: zbus::message::Header<'_>) {
        self.release(Sensor::Proximity, &hdr);
    }

    #[zbus(property)]
    fn has_accelerometer(&self) -> bool {
        lock(&self.state).has_accelerometer
    }

    #[zbus(property)]
    fn accelerometer_orientation(&self) -> String {
        lock(&self.state).orientation.clone()
    }

    #[zbus(property)]
    fn has_ambient_light(&self) -> bool {
        lock(&self.state).has_light
    }

    /// Android gives lux.
    #[zbus(property)]
    fn light_level_unit(&self) -> String {
        "lux".into()
    }

    #[zbus(property)]
    fn light_level(&self) -> f64 {
        lock(&self.state).light
    }

    #[zbus(property)]
    fn has_proximity(&self) -> bool {
        lock(&self.state).has_proximity
    }

    #[zbus(property)]
    fn proximity_near(&self) -> bool {
        lock(&self.state).proximity_near
    }
}

/// The compass object the real proxy also has; Android's heading isn't passed on, so it has none.
struct Compass;

#[zbus::interface(name = "net.hadess.SensorProxy.Compass")]
impl Compass {
    fn claim_compass(&self) {}

    fn release_compass(&self) {}

    #[zbus(property)]
    fn has_compass(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn compass_heading(&self) -> f64 {
        -1.0
    }
}

/// The served sensors. Keep it to keep serving.
pub struct Server {
    conn: zbus::blocking::Connection,
    state: Shared,
}

impl Server {
    /// Serves on `conn` (the container's system bus); `notify` hears which sensors are wanted. Fails if
    /// a real iio-sensor-proxy owns the name.
    pub fn serve(conn: zbus::blocking::Connection, notify: Notify) -> Result<Server> {
        let ctx = |e: zbus::Error| Error::internal(format!("system bus: {e}"));
        let state: Shared = Arc::new(Mutex::new(State::default()));
        let os = conn.object_server();
        crate::dbus_properties::at(
            &os,
            PATH,
            Proxy {
                state: state.clone(),
                notify: notify.clone(),
            },
        )
        .map_err(ctx)?;
        crate::dbus_properties::at(&os, COMPASS_PATH, Compass).map_err(ctx)?;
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
        watch_claimants(&conn, state.clone(), notify);
        Ok(Server { conn, state })
    }

    /// Takes a reading from the host, announcing what changed.
    pub fn set(&self, r: &Reading) -> Result<()> {
        let changed = lock(&self.state).apply(r);
        if changed.is_empty() {
            return Ok(());
        }
        let ctx = |e: zbus::Error| Error::internal(format!("system bus: {e}"));
        let iface = self
            .conn
            .object_server()
            .interface::<_, Proxy>(PATH)
            .map_err(ctx)?;
        let e = iface.signal_emitter();
        let p = iface.get();
        for name in changed {
            let r = match name {
                "HasAccelerometer" => zbus::block_on(p.has_accelerometer_changed(e)),
                "AccelerometerOrientation" => {
                    zbus::block_on(p.accelerometer_orientation_changed(e))
                }
                "HasAmbientLight" => zbus::block_on(p.has_ambient_light_changed(e)),
                "LightLevel" => zbus::block_on(p.light_level_changed(e)),
                "HasProximity" => zbus::block_on(p.has_proximity_changed(e)),
                _ => zbus::block_on(p.proximity_near_changed(e)),
            };
            r.map_err(ctx)?;
        }
        Ok(())
    }

    /// The sensors something in the guest has claimed.
    pub fn wanted(&self) -> Wanted {
        lock(&self.state).wanted()
    }
}

/// Drops a client's claims when it leaves the bus, so the host can stop listening.
fn watch_claimants(conn: &zbus::blocking::Connection, state: Shared, notify: Notify) {
    let Ok(proxy) = zbus::blocking::fdo::DBusProxy::new(conn) else {
        return;
    };
    let Ok(changes) = proxy.receive_name_owner_changed() else {
        return;
    };
    std::thread::spawn(move || {
        for change in changes {
            let Ok(args) = change.args() else { continue };
            let name = args.name().to_string();
            if !name.starts_with(':') || args.new_owner().is_some() {
                continue;
            }
            with_claims(&state, &notify, |s| s.release_all_of(&name));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;

    #[test]
    fn readings_change_only_what_they_say() {
        let mut s = State::default();
        let r: Reading = serde_json::from_str(
            r#"{"has_accelerometer":true,"orientation":"normal","has_light":true,"light":120.5}"#,
        )
        .unwrap();
        assert_eq!(
            s.apply(&r),
            [
                "HasAccelerometer",
                "HasAmbientLight",
                "AccelerometerOrientation",
                "LightLevel"
            ]
        );
        assert!(s.apply(&r).is_empty(), "nothing new");
        let r = Reading {
            orientation: Some("sideways".into()),
            light: Some(f64::NAN),
            proximity_near: Some(true),
            ..Default::default()
        };
        assert_eq!(s.apply(&r), ["ProximityNear", "AccelerometerOrientation"]);
        assert_eq!(s.orientation, "undefined");
        assert!((s.light - 120.5).abs() < f64::EPSILON);
    }

    #[test]
    fn claims_track_clients() {
        let mut s = State::default();
        assert_eq!(s.wanted(), Wanted::default());
        s.claim(Sensor::Light, ":1.4");
        s.claim(Sensor::Light, ":1.5");
        s.claim(Sensor::Accelerometer, ":1.5");
        assert_eq!(
            s.wanted(),
            Wanted {
                accelerometer: true,
                light: true,
                proximity: false
            }
        );
        s.release(Sensor::Light, ":1.4");
        assert!(s.wanted().light);
        s.release_all_of(":1.5");
        assert_eq!(s.wanted(), Wanted::default());
        assert_eq!(
            serde_json::to_string(&Wanted {
                light: true,
                ..Default::default()
            })
            .unwrap(),
            r#"{"accelerometer":false,"light":true,"proximity":false}"#
        );
    }

    #[test]
    fn serves_the_sensors_on_a_bus() {
        let Ok(mut daemon) = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            eprintln!("skipped: no dbus-daemon");
            return;
        };
        let mut addr = String::new();
        std::io::BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut addr)
            .unwrap();
        let conn = |a: &str| {
            zbus::blocking::connection::Builder::address(a)
                .unwrap()
                .build()
                .unwrap()
        };
        let heard: Arc<Mutex<Vec<Wanted>>> = Arc::default();
        let notify: Notify = {
            let heard = heard.clone();
            Arc::new(move |w| heard.lock().unwrap().push(w))
        };
        let server = Server::serve(conn(addr.trim()), notify).unwrap();
        server
            .set(&Reading {
                has_light: Some(true),
                light: Some(300.0),
                has_accelerometer: Some(true),
                orientation: Some("left-up".into()),
                ..Default::default()
            })
            .unwrap();

        let client = conn(addr.trim());
        let proxy = zbus::blocking::Proxy::new(&client, NAME, PATH, NAME).unwrap();
        assert!(proxy.get_property::<bool>("HasAmbientLight").unwrap());
        assert_eq!(
            proxy.get_property::<String>("LightLevelUnit").unwrap(),
            "lux"
        );
        assert!((proxy.get_property::<f64>("LightLevel").unwrap() - 300.0).abs() < 1e-9);
        assert_eq!(
            proxy
                .get_property::<String>("AccelerometerOrientation")
                .unwrap(),
            "left-up"
        );
        assert!(!proxy.get_property::<bool>("HasProximity").unwrap());
        let compass = zbus::blocking::Proxy::new(
            &client,
            NAME,
            COMPASS_PATH,
            "net.hadess.SensorProxy.Compass",
        )
        .unwrap();
        assert!(!compass.get_property::<bool>("HasCompass").unwrap());
        let all = crate::dbus_properties::get_all(&client, NAME, PATH);
        assert!(bool::try_from(all["HasAmbientLight"].clone()).unwrap());
        let all = crate::dbus_properties::get_all(&client, NAME, COMPASS_PATH);
        assert!(!bool::try_from(all["HasCompass"].clone()).unwrap());

        // The first claim and the last release reach the host; a client that leaves releases too.
        proxy.call_method("ClaimLight", &()).unwrap();
        proxy.call_method("ClaimLight", &()).unwrap();
        assert!(server.wanted().light);
        proxy.call_method("ReleaseLight", &()).unwrap();
        assert!(!server.wanted().light);
        // A claimant on a connection of its own, which then leaves the bus.
        let claimant = conn(addr.trim());
        claimant
            .call_method(Some(NAME), PATH, Some(NAME), "ClaimAccelerometer", &())
            .unwrap();
        assert!(server.wanted().accelerometer);
        drop(claimant);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while server.wanted().accelerometer && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!server.wanted().accelerometer);
        let heard = heard.lock().unwrap().clone();
        assert_eq!(
            heard,
            [
                Wanted {
                    light: true,
                    ..Default::default()
                },
                Wanted::default(),
                Wanted {
                    accelerometer: true,
                    ..Default::default()
                },
                Wanted::default(),
            ]
        );
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
}
