//! A read-only stand-in for ModemManager (`org.freedesktop.ModemManager1`) on the container's system
//! bus: the phone's operator and signal, not a modem for Linux.
//!
//! A phone shell's top bar (Phosh, Plasma Mobile) asks ModemManager for the operator's name and the
//! signal strength, and shows "no SIM" without one. `droidc host-link` serves one modem,
//! `/org/freedesktop/ModemManager1/Modem/0`, under an `ObjectManager` on
//! `/org/freedesktop/ModemManager1`, from the host's `/run/android/telephony` files: `operator`,
//! `signal` (Android's 0 to 4, served as 0 to 100 percent) and `call_state`. The files are read
//! again every [`POLL`], and a change goes out as `PropertiesChanged`.
//!
//! The modem can't be enabled, disabled, reset or commanded, and there is no SIM, messaging or
//! voice interface: calls and texts stay Android's (a `tel:` or `sms:` link opens Android's own
//! app, see `open.rs`). With the files unreadable (phone status not allowed) nothing is served. A
//! real ModemManager that owns the name is left in charge.

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zbus::zvariant::{OwnedObjectPath, Value};

pub const NAME: &str = "org.freedesktop.ModemManager1";
pub const ROOT: &str = "/org/freedesktop/ModemManager1";
pub const MODEM_PATH: &str = "/org/freedesktop/ModemManager1/Modem/0";
pub const MODEM_INTERFACE: &str = "org.freedesktop.ModemManager1.Modem";
pub const MODEM_3GPP_INTERFACE: &str = "org.freedesktop.ModemManager1.Modem.Modem3gpp";
/// Where the host's files are in the guest.
pub const FILES: &str = "/run/android/telephony";
pub const POLL: Duration = Duration::from_secs(5);

/// `MM_MODEM_STATE_REGISTERED` and `MM_MODEM_STATE_CONNECTED`'s neighbours that are used here.
const STATE_ENABLED: i32 = 6;
const STATE_REGISTERED: i32 = 8;
/// `MM_MODEM_3GPP_REGISTRATION_STATE_*`.
const REGISTRATION_IDLE: u32 = 0;
const REGISTRATION_HOME: u32 = 1;

/// What the host's files say.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Status {
    /// Empty when there is none (no SIM, or no service).
    pub operator: String,
    /// 0 to 100.
    pub signal: u32,
    /// `idle`, `ringing` or `offhook`; empty when unknown.
    pub call_state: String,
}

impl Status {
    fn registered(&self) -> bool {
        !self.operator.is_empty()
    }
}

/// Android's 0 to 4 as a percentage.
#[must_use]
pub fn percent(level: u32) -> u32 {
    level.min(4) * 25
}

/// None when no file says anything (phone status isn't allowed, or the device has no telephony).
#[must_use]
pub fn read(dir: &Path) -> Option<Status> {
    let field = |name: &str| -> Option<String> {
        let text = std::fs::read_to_string(dir.join(name)).ok()?;
        let text = text.trim();
        (!text.is_empty() && text != "unknown").then(|| text.to_string())
    };
    let (operator, signal, call_state) = (field("operator"), field("signal"), field("call_state"));
    if operator.is_none() && signal.is_none() && call_state.is_none() {
        return None;
    }
    Some(Status {
        operator: operator.unwrap_or_default(),
        signal: signal
            .and_then(|s| s.parse::<u32>().ok())
            .map(percent)
            .unwrap_or(0),
        call_state: call_state.unwrap_or_default(),
    })
}

type Shared = Arc<Mutex<Status>>;

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, Status> {
    s.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn unsupported<T>() -> zbus::fdo::Result<T> {
    Err(zbus::fdo::Error::NotSupported(
        "the modem is Android's: this only shows its operator and signal".into(),
    ))
}

struct Modem(Shared);

#[zbus::interface(name = "org.freedesktop.ModemManager1.Modem")]
impl Modem {
    fn enable(&self, _enable: bool) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn reset(&self) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn set_power_state(&self, _state: u32) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn command(&self, _cmd: &str, _timeout: u32) -> zbus::fdo::Result<String> {
        unsupported()
    }

    #[zbus(property)]
    fn state(&self) -> i32 {
        if lock(&self.0).registered() {
            STATE_REGISTERED
        } else {
            STATE_ENABLED
        }
    }
    /// Percent, and whether it was read recently.
    #[zbus(property)]
    fn signal_quality(&self) -> (u32, bool) {
        (lock(&self.0).signal, true)
    }
    /// `MM_MODEM_ACCESS_TECHNOLOGY_UNKNOWN`: the host doesn't say.
    #[zbus(property)]
    fn access_technologies(&self) -> u32 {
        0
    }
    /// `MM_MODEM_POWER_STATE_ON`.
    #[zbus(property)]
    fn power_state(&self) -> u32 {
        3
    }
    /// `MM_MODEM_LOCK_NONE`.
    #[zbus(property)]
    fn unlock_required(&self) -> u32 {
        1
    }
    #[zbus(property)]
    fn sim(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from("/").expect("a constant path")
    }
    #[zbus(property)]
    fn bearers(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }
    #[zbus(property)]
    fn manufacturer(&self) -> &str {
        "Android"
    }
    #[zbus(property)]
    fn model(&self) -> &str {
        "Android"
    }
    #[zbus(property)]
    fn device(&self) -> &str {
        "android"
    }
    #[zbus(property)]
    fn device_identifier(&self) -> &str {
        "android"
    }
    #[zbus(property)]
    fn primary_port(&self) -> &str {
        "android"
    }
    /// Never given to the guest.
    #[zbus(property)]
    fn equipment_identifier(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn own_numbers(&self) -> Vec<String> {
        Vec::new()
    }
    #[zbus(property)]
    fn state_failed_reason(&self) -> u32 {
        0
    }
}

struct Modem3gpp(Shared);

#[zbus::interface(name = "org.freedesktop.ModemManager1.Modem.Modem3gpp")]
impl Modem3gpp {
    fn register(&self, _operator_id: &str) -> zbus::fdo::Result<()> {
        unsupported()
    }

    #[zbus(property)]
    fn operator_name(&self) -> String {
        lock(&self.0).operator.clone()
    }
    #[zbus(property)]
    fn operator_code(&self) -> &str {
        ""
    }
    #[zbus(property)]
    fn registration_state(&self) -> u32 {
        if lock(&self.0).registered() {
            REGISTRATION_HOME
        } else {
            REGISTRATION_IDLE
        }
    }
    #[zbus(property)]
    fn imei(&self) -> &str {
        ""
    }
}

/// The stand-in on a bus. It serves while this is kept.
pub struct Server {
    conn: zbus::blocking::Connection,
    dir: PathBuf,
    status: Shared,
}

impl Server {
    /// Serves ModemManager on `conn` from the files in `dir`.
    ///
    /// # Errors
    /// The files say nothing, or another service owns the name.
    pub fn serve(conn: zbus::blocking::Connection, dir: PathBuf) -> Result<Server> {
        let ctx = |e: zbus::Error| Error::internal(format!("system bus: {e}"));
        let Some(status) = read(&dir) else {
            return Err(Error::new(
                crate::error::ErrorKind::NotFound,
                format!("no phone status in {}", dir.display()),
            ));
        };
        let status: Shared = Arc::new(Mutex::new(status));
        {
            let os = conn.object_server();
            os.at(MODEM_PATH, Modem(status.clone())).map_err(ctx)?;
            os.at(MODEM_PATH, Modem3gpp(status.clone())).map_err(ctx)?;
            os.at(ROOT, zbus::fdo::ObjectManager).map_err(ctx)?;
        }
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
        let server = Server { conn, dir, status };
        let (conn, dir, weak) = (
            server.conn.clone(),
            server.dir.clone(),
            Arc::downgrade(&server.status),
        );
        std::thread::spawn(move || loop {
            std::thread::sleep(POLL);
            let Some(status) = weak.upgrade() else { return };
            refresh(&conn, &dir, &status);
        });
        Ok(server)
    }

    /// Reads the files again, as the background thread does every [`POLL`].
    pub fn refresh(&self) {
        refresh(&self.conn, &self.dir, &self.status);
    }
}

fn refresh(conn: &zbus::blocking::Connection, dir: &Path, status: &Shared) {
    // Unreadable now (phone status was taken back): no operator, no signal.
    let new = read(dir).unwrap_or_default();
    let old = std::mem::replace(&mut *lock(status), new.clone());
    let changed = |iface: &str, props: HashMap<&str, Value<'_>>| {
        if !props.is_empty() {
            let _ = conn.emit_signal(
                None::<&str>,
                MODEM_PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &(iface, props, Vec::<&str>::new()),
            );
        }
    };
    let mut modem = HashMap::new();
    let mut gpp = HashMap::new();
    if old.signal != new.signal {
        modem.insert("SignalQuality", Value::from((new.signal, true)));
    }
    if old.registered() != new.registered() {
        let (state, reg) = if new.registered() {
            (STATE_REGISTERED, REGISTRATION_HOME)
        } else {
            (STATE_ENABLED, REGISTRATION_IDLE)
        };
        modem.insert("State", Value::from(state));
        gpp.insert("RegistrationState", Value::from(reg));
    }
    if old.operator != new.operator {
        gpp.insert("OperatorName", Value::from(new.operator.clone()));
    }
    changed(MODEM_INTERFACE, modem);
    changed(MODEM_3GPP_INTERFACE, gpp);
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::OwnedValue;

    fn write(dir: &Path, operator: &str, signal: &str, call: &str) {
        std::fs::write(dir.join("operator"), operator).unwrap();
        std::fs::write(dir.join("signal"), signal).unwrap();
        std::fs::write(dir.join("call_state"), call).unwrap();
    }

    #[test]
    fn files_become_a_status() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(read(tmp.path()).is_none(), "no files");
        write(tmp.path(), "unknown\n", "unknown\n", "unknown\n");
        assert!(read(tmp.path()).is_none(), "nothing allowed");
        write(tmp.path(), "Example Mobile\n", "3\n", "idle\n");
        assert_eq!(
            read(tmp.path()),
            Some(Status {
                operator: "Example Mobile".into(),
                signal: 75,
                call_state: "idle".into()
            })
        );
        write(tmp.path(), "unknown\n", "9\n", "idle\n");
        let s = read(tmp.path()).unwrap();
        assert_eq!((s.operator.as_str(), s.signal), ("", 100));
        assert!(!s.registered());
    }

    #[test]
    fn serves_the_operator_and_signal_on_a_bus() {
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
        assert!(Server::serve(conn(addr.trim()), tmp.path().into()).is_err());
        write(tmp.path(), "Example Mobile\n", "2\n", "idle\n");
        let server = Server::serve(conn(addr.trim()), tmp.path().into()).unwrap();

        let app = conn(addr.trim());
        let get = |iface: &str, prop: &str| -> OwnedValue {
            app.call_method(
                Some(NAME),
                MODEM_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &(iface, prop),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap()
        };
        let managed: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> = app
            .call_method(
                Some(NAME),
                ROOT,
                Some("org.freedesktop.DBus.ObjectManager"),
                "GetManagedObjects",
                &(),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        let modem = &managed[&OwnedObjectPath::try_from(MODEM_PATH).unwrap()];
        assert!(modem.contains_key(MODEM_INTERFACE) && modem.contains_key(MODEM_3GPP_INTERFACE));
        assert_eq!(
            String::try_from(get(MODEM_3GPP_INTERFACE, "OperatorName")).unwrap(),
            "Example Mobile"
        );
        assert_eq!(
            <(u32, bool)>::try_from(get(MODEM_INTERFACE, "SignalQuality")).unwrap(),
            (50, true)
        );
        assert_eq!(
            i32::try_from(get(MODEM_INTERFACE, "State")),
            Ok(STATE_REGISTERED)
        );
        assert!(app
            .call_method(
                Some(NAME),
                MODEM_PATH,
                Some(MODEM_INTERFACE),
                "Enable",
                &(false,)
            )
            .is_err());

        // Service is lost.
        write(tmp.path(), "unknown\n", "0\n", "idle\n");
        server.refresh();
        assert_eq!(
            String::try_from(get(MODEM_3GPP_INTERFACE, "OperatorName")).unwrap(),
            ""
        );
        assert_eq!(
            i32::try_from(get(MODEM_INTERFACE, "State")),
            Ok(STATE_ENABLED)
        );
        assert_eq!(
            <(u32, bool)>::try_from(get(MODEM_INTERFACE, "SignalQuality")).unwrap(),
            (0, true)
        );
    }
}
