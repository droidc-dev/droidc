//! A read-only stand-in for BlueZ (`org.bluez`) on the container's system bus: what the phone is
//! paired with, not a radio for Linux.
//!
//! The guest has no Bluetooth controller, so desktop settings and status menus show "no Bluetooth
//! adapters found". `droidc host-link` serves one adapter, `/org/bluez/hci0`, and one device for
//! each line of the host's `/run/android/bluetooth/paired` file (address, kind, name), under an
//! `ObjectManager` on `/` as BlueZ's clients expect. `Powered` follows the host's
//! `bluetooth/state` file. The files are read again every [`POLL`], and devices come and go with
//! their lines.
//!
//! Nothing here can be changed or connected: powering, discovery, pairing, connecting and removing
//! all answer `org.bluez.Error.NotSupported`, and `Connected` is always false because the host
//! doesn't say. With the files unreadable (Bluetooth not allowed) nothing is served at all, so the
//! guest shows no adapter rather than an empty one. A real bluetoothd that owns the name is left in
//! charge.

use crate::error::{Error, Result};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zbus::zvariant::{OwnedObjectPath, Value};

pub const NAME: &str = "org.bluez";
pub const ADAPTER_PATH: &str = "/org/bluez/hci0";
pub const ADAPTER_INTERFACE: &str = "org.bluez.Adapter1";
pub const DEVICE_INTERFACE: &str = "org.bluez.Device1";
/// Where the host's files are in the guest.
pub const FILES: &str = "/run/android/bluetooth";
pub const POLL: Duration = Duration::from_secs(5);

/// One paired device, from a line of the `paired` file.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    /// Upper case, colon separated.
    pub address: String,
    pub kind: String,
    pub name: String,
}

impl Device {
    /// BlueZ's object path for the device.
    #[must_use]
    pub fn path(&self) -> String {
        format!("{ADAPTER_PATH}/dev_{}", self.address.replace(':', "_"))
    }

    /// The icon name BlueZ gives a device of this kind; empty when it has none.
    #[must_use]
    pub fn icon(&self) -> &'static str {
        match self.kind.as_str() {
            "computer" => "computer",
            "phone" => "phone",
            "audio" => "audio-headset",
            "input" => "input-keyboard",
            "imaging" => "printer",
            _ => "",
        }
    }
}

fn is_address(s: &str) -> bool {
    let parts: Vec<&str> = s.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The devices in a `paired` file: `address kind name` a line. Lines that aren't one are left out,
/// and an address listed twice counts once.
#[must_use]
pub fn parse_paired(text: &str) -> Vec<Device> {
    let mut seen = BTreeMap::new();
    for line in text.lines() {
        let mut parts = line.trim().splitn(3, ' ');
        let (Some(address), Some(kind)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !is_address(address) {
            continue;
        }
        let address = address.to_ascii_uppercase();
        let name = parts.next().unwrap_or("").trim().to_string();
        seen.entry(address.clone()).or_insert(Device {
            name: if name.is_empty() {
                address.clone()
            } else {
                name
            },
            address,
            kind: kind.to_string(),
        });
    }
    seen.into_values().collect()
}

/// What the host's files say: whether Bluetooth is on, and the paired devices. None when the state
/// file can't be read or says neither `on` nor `off` (Bluetooth isn't allowed, or isn't there).
#[must_use]
pub fn read(dir: &Path) -> Option<(bool, Vec<Device>)> {
    let on = match std::fs::read_to_string(dir.join("state")).ok()?.trim() {
        "on" => true,
        "off" => false,
        _ => return None,
    };
    let paired = std::fs::read_to_string(dir.join("paired")).unwrap_or_default();
    Some((on, parse_paired(&paired)))
}

fn unsupported<T>() -> zbus::fdo::Result<T> {
    Err(zbus::fdo::Error::NotSupported(
        "Bluetooth here only lists what the phone is paired with".into(),
    ))
}

struct Adapter {
    powered: Arc<Mutex<bool>>,
}

#[zbus::interface(name = "org.bluez.Adapter1")]
impl Adapter {
    fn start_discovery(&self) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn stop_discovery(&self) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn remove_device(&self, _device: OwnedObjectPath) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn set_discovery_filter(&self, _filter: HashMap<String, Value<'_>>) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn get_discovery_filters(&self) -> Vec<String> {
        Vec::new()
    }

    /// The phone's own address isn't given to apps, so this is BlueZ's "none".
    #[zbus(property)]
    fn address(&self) -> &str {
        "00:00:00:00:00:00"
    }
    #[zbus(property)]
    fn address_type(&self) -> &str {
        "public"
    }
    #[zbus(property)]
    fn name(&self) -> &str {
        "Android"
    }
    #[zbus(property)]
    fn alias(&self) -> &str {
        "Android"
    }
    #[zbus(property)]
    fn class(&self) -> u32 {
        0
    }
    #[zbus(property)]
    fn powered(&self) -> bool {
        *self.powered.lock().unwrap_or_else(|e| e.into_inner())
    }
    #[zbus(property)]
    fn set_powered(&self, _on: bool) -> zbus::fdo::Result<()> {
        unsupported()
    }
    #[zbus(property)]
    fn power_state(&self) -> &str {
        if self.powered() {
            "on"
        } else {
            "off"
        }
    }
    #[zbus(property)]
    fn discoverable(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn pairable(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn discovering(&self) -> bool {
        false
    }
    #[zbus(property, name = "UUIDs")]
    fn uuids(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Dev(Device);

#[zbus::interface(name = "org.bluez.Device1")]
impl Dev {
    fn connect(&self) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn disconnect(&self) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn pair(&self) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn cancel_pairing(&self) -> zbus::fdo::Result<()> {
        unsupported()
    }

    #[zbus(property)]
    fn address(&self) -> &str {
        &self.0.address
    }
    #[zbus(property)]
    fn address_type(&self) -> &str {
        "public"
    }
    #[zbus(property)]
    fn name(&self) -> &str {
        &self.0.name
    }
    #[zbus(property)]
    fn alias(&self) -> &str {
        &self.0.name
    }
    #[zbus(property)]
    fn icon(&self) -> &str {
        self.0.icon()
    }
    #[zbus(property)]
    fn paired(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn bonded(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn trusted(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn blocked(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn legacy_pairing(&self) -> bool {
        false
    }
    /// Always false: the host's file doesn't say what is connected.
    #[zbus(property)]
    fn connected(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn services_resolved(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn adapter(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from(ADAPTER_PATH).expect("a constant path")
    }
    #[zbus(property, name = "UUIDs")]
    fn uuids(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Inner {
    dir: PathBuf,
    powered: Arc<Mutex<bool>>,
    /// Served now, by object path.
    devices: HashMap<String, Device>,
}

/// The stand-in on a bus. It serves while this is kept.
pub struct Server {
    conn: zbus::blocking::Connection,
    inner: Arc<Mutex<Inner>>,
}

impl Server {
    /// Serves BlueZ on `conn` from the files in `dir`.
    ///
    /// # Errors
    /// The files don't say whether Bluetooth is on, or another service owns the name.
    pub fn serve(conn: zbus::blocking::Connection, dir: PathBuf) -> Result<Server> {
        let ctx = |e: zbus::Error| Error::internal(format!("system bus: {e}"));
        let Some((on, _)) = read(&dir) else {
            return Err(Error::new(
                crate::error::ErrorKind::NotFound,
                format!("no Bluetooth state in {}", dir.display()),
            ));
        };
        let powered = Arc::new(Mutex::new(on));
        {
            let os = conn.object_server();
            os.at(
                ADAPTER_PATH,
                Adapter {
                    powered: powered.clone(),
                },
            )
            .map_err(ctx)?;
            os.at("/", zbus::fdo::ObjectManager).map_err(ctx)?;
        }
        let server = Server {
            conn,
            inner: Arc::new(Mutex::new(Inner {
                dir,
                powered,
                devices: HashMap::new(),
            })),
        };
        // Before the name is ours, so a client's first listing is whole.
        server.refresh();
        use zbus::fdo::RequestNameFlags as F;
        match server
            .conn
            .request_name_with_flags(NAME, F::DoNotQueue.into())
        {
            Ok(zbus::fdo::RequestNameReply::PrimaryOwner) => {}
            Ok(_) => {
                return Err(Error::new(
                    crate::error::ErrorKind::Locked,
                    format!("{NAME} is owned by another service"),
                ))
            }
            Err(e) => return Err(ctx(e)),
        }
        let (conn, weak) = (server.conn.clone(), Arc::downgrade(&server.inner));
        std::thread::spawn(move || loop {
            std::thread::sleep(POLL);
            let Some(inner) = weak.upgrade() else { return };
            refresh(&conn, &inner);
        });
        Ok(server)
    }

    /// Reads the files again, as the background thread does every [`POLL`].
    pub fn refresh(&self) {
        refresh(&self.conn, &self.inner);
    }
}

fn refresh(conn: &zbus::blocking::Connection, inner: &Arc<Mutex<Inner>>) {
    let mut s = inner.lock().unwrap_or_else(|e| e.into_inner());
    // Unreadable now (Bluetooth was taken back): off, and paired with nothing.
    let (on, devices) = read(&s.dir).unwrap_or((false, Vec::new()));
    let os = conn.object_server();
    let wanted: HashMap<String, Device> = devices.into_iter().map(|d| (d.path(), d)).collect();
    let gone: Vec<String> = s
        .devices
        .iter()
        .filter(|(p, d)| wanted.get(*p) != Some(d))
        .map(|(p, _)| p.clone())
        .collect();
    for path in gone {
        let _ = os.remove::<Dev, _>(path.as_str());
        s.devices.remove(&path);
    }
    for (path, d) in wanted {
        if !s.devices.contains_key(&path) && os.at(path.as_str(), Dev(d.clone())).unwrap_or(false) {
            s.devices.insert(path, d);
        }
    }
    let changed = {
        let mut p = s.powered.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *p, on) != on
    };
    if changed {
        let props: HashMap<&str, Value<'_>> = HashMap::from([
            ("Powered", Value::from(on)),
            ("PowerState", Value::from(if on { "on" } else { "off" })),
        ]);
        let _ = conn.emit_signal(
            None::<&str>,
            ADAPTER_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            &(ADAPTER_INTERFACE, props, Vec::<&str>::new()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::{OwnedObjectPath, OwnedValue};

    #[test]
    fn paired_lines_become_devices() {
        let devices = parse_paired(
            "aa:bb:cc:dd:ee:ff audio Somebody's Buds Pro\n\
             not-an-address audio x\n\
             00:11:22:33:44:55 input\n\
             AA:BB:CC:DD:EE:FF audio again\n\n",
        );
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].address, "00:11:22:33:44:55");
        assert_eq!(devices[0].name, "00:11:22:33:44:55", "no name: its address");
        assert_eq!(devices[0].icon(), "input-keyboard");
        assert_eq!(devices[1].name, "Somebody's Buds Pro");
        assert_eq!(devices[1].path(), "/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF");
        assert_eq!(devices[1].icon(), "audio-headset");
    }

    #[test]
    fn unknown_state_serves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(read(tmp.path()).is_none());
        std::fs::write(tmp.path().join("state"), "unknown\n").unwrap();
        assert!(read(tmp.path()).is_none());
        std::fs::write(tmp.path().join("state"), "off\n").unwrap();
        assert_eq!(read(tmp.path()), Some((false, Vec::new())));
    }

    type Managed = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

    #[test]
    fn serves_the_adapter_and_paired_devices_on_a_bus() {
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
        assert!(
            Server::serve(conn(addr.trim()), tmp.path().into()).is_err(),
            "nothing to serve without a state"
        );
        std::fs::write(tmp.path().join("state"), "on\n").unwrap();
        std::fs::write(tmp.path().join("paired"), "AA:BB:CC:DD:EE:FF audio Buds\n").unwrap();
        let server = Server::serve(conn(addr.trim()), tmp.path().into()).unwrap();

        let app = conn(addr.trim());
        let managed = || -> Managed {
            app.call_method(
                Some(NAME),
                "/",
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap()
        };
        let dev = OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF").unwrap();
        let adapter = OwnedObjectPath::try_from(ADAPTER_PATH).unwrap();
        let all = managed();
        assert_eq!(
            bool::try_from(
                all[&adapter][ADAPTER_INTERFACE]["Powered"]
                    .try_clone()
                    .unwrap()
            ),
            Ok(true)
        );
        let props = &all[&dev][DEVICE_INTERFACE];
        assert_eq!(
            String::try_from(props["Name"].try_clone().unwrap()).unwrap(),
            "Buds"
        );
        assert_eq!(
            bool::try_from(props["Paired"].try_clone().unwrap()),
            Ok(true)
        );
        assert_eq!(
            bool::try_from(props["Connected"].try_clone().unwrap()),
            Ok(false)
        );

        // Nothing can be changed from here.
        assert!(app
            .call_method(
                Some(NAME),
                ADAPTER_PATH,
                Some(ADAPTER_INTERFACE),
                "StartDiscovery",
                &()
            )
            .is_err());
        assert!(app
            .call_method(
                Some(NAME),
                dev.as_str(),
                Some(DEVICE_INTERFACE),
                "Connect",
                &()
            )
            .is_err());

        // The phone forgets the device and turns Bluetooth off.
        std::fs::write(tmp.path().join("state"), "off\n").unwrap();
        std::fs::write(tmp.path().join("paired"), "").unwrap();
        server.refresh();
        let all = managed();
        assert!(!all.contains_key(&dev));
        assert_eq!(
            bool::try_from(
                all[&adapter][ADAPTER_INTERFACE]["Powered"]
                    .try_clone()
                    .unwrap()
            ),
            Ok(false)
        );
    }
}
