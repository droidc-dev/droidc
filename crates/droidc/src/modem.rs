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
//! The modem can't be enabled, disabled, reset or commanded, and there is no SIM or messaging
//! interface: texts stay Android's (an `sms:` link opens Android's own app, see `open.rs`).
//!
//! `Modem.Voice` lets a Linux dialer (GNOME Calls) start a call: `CreateCall` makes a call object,
//! and its `Start` hands the number to the host as a `tel:` link, which Android's own dialer shows
//! for the person to confirm. The call is Android's from there, so the object ends at once
//! (`terminated`) and no audio, incoming call or call state ever comes through here. With the files unreadable (phone status not allowed) nothing is served. A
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

/// `MM_CALL_STATE_UNKNOWN` and `MM_CALL_STATE_TERMINATED`.
const CALL_UNKNOWN: i32 = 0;
const CALL_TERMINATED: i32 = 7;
/// `MM_CALL_DIRECTION_OUTGOING`.
const CALL_OUTGOING: i32 = 2;
pub const CALL_INTERFACE: &str = "org.freedesktop.ModemManager1.Call";
pub const VOICE_INTERFACE: &str = "org.freedesktop.ModemManager1.Modem.Voice";
/// Calls kept at once; a dialer deletes its own, this bounds one that doesn't.
const MAX_CALLS: usize = 16;

/// Hands a `tel:` link to the host.
pub type Dial = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;

/// A number as a `tel:` link: digits with `+` first if at all, `*` and `#`; spaces, dashes, dots and
/// brackets are dropped. None for anything else, or for nothing to dial.
#[must_use]
pub fn tel(number: &str) -> Option<String> {
    let mut out = String::new();
    for c in number.trim().chars() {
        match c {
            '0'..='9' | '*' | '#' => out.push(c),
            '+' if out.is_empty() => out.push(c),
            ' ' | '-' | '.' | '(' | ')' => {}
            _ => return None,
        }
    }
    (out.len() <= 32 && out.chars().any(|c| c.is_ascii_digit()))
        .then(|| format!("tel:{}", out.replace('#', "%23")))
}

struct Call {
    number: String,
    state: Arc<Mutex<i32>>,
    dial: Dial,
}

#[zbus::interface(name = "org.freedesktop.ModemManager1.Call")]
impl Call {
    /// Hands the number to the host; the call is Android's from there.
    async fn start(
        &self,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let uri = tel(&self.number)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("not a phone number".into()))?;
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if *state != CALL_UNKNOWN {
                return Err(zbus::fdo::Error::Failed(
                    "the call was already started".into(),
                ));
            }
            *state = CALL_TERMINATED;
        }
        (self.dial)(&uri).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        // Reason 0, unknown: what became of it is Android's to know.
        let _ = Self::call_state_changed(&emitter, CALL_UNKNOWN, CALL_TERMINATED, 0).await;
        Ok(())
    }
    fn accept(&self) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn hangup(&self) -> zbus::fdo::Result<()> {
        unsupported()
    }
    fn send_dtmf(&self, _dtmf: &str) -> zbus::fdo::Result<()> {
        unsupported()
    }

    // Named apart from the `State` property's own change notifier.
    #[zbus(signal, name = "StateChanged")]
    async fn call_state_changed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        old: i32,
        new: i32,
        reason: u32,
    ) -> zbus::Result<()>;

    #[zbus(property)]
    fn state(&self) -> i32 {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    #[zbus(property)]
    fn state_reason(&self) -> i32 {
        0
    }
    #[zbus(property)]
    fn direction(&self) -> i32 {
        CALL_OUTGOING
    }
    #[zbus(property)]
    fn number(&self) -> &str {
        &self.number
    }
    #[zbus(property)]
    fn multiparty(&self) -> bool {
        false
    }
}

struct Voice {
    dial: Dial,
    calls: Mutex<(u32, Vec<String>)>,
}

#[zbus::interface(name = "org.freedesktop.ModemManager1.Modem.Voice")]
impl Voice {
    fn list_calls(&self) -> Vec<OwnedObjectPath> {
        let calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        calls
            .1
            .iter()
            .filter_map(|p| OwnedObjectPath::try_from(p.as_str()).ok())
            .collect()
    }

    /// `properties` must hold `number`; the call starts with its own `Start`.
    async fn create_call(
        &self,
        properties: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let number = properties
            .get("number")
            .and_then(|v| <&str>::try_from(v).ok())
            .filter(|n| tel(n).is_some())
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("number: not a phone number".into()))?
            .to_string();
        let (path, oldest) = {
            let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
            calls.0 += 1;
            let path = format!("{ROOT}/Call/{}", calls.0);
            calls.1.push(path.clone());
            let oldest = (calls.1.len() > MAX_CALLS).then(|| calls.1.remove(0));
            (path, oldest)
        };
        if let Some(old) = oldest {
            let _ = server.remove::<Call, _>(old.as_str()).await;
        }
        let call = Call {
            number,
            state: Arc::new(Mutex::new(CALL_UNKNOWN)),
            dial: self.dial.clone(),
        };
        server
            .at(path.as_str(), call)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let path =
            OwnedObjectPath::try_from(path).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        let _ = Self::call_added(&emitter, path.clone()).await;
        Ok(path)
    }

    async fn delete_call(
        &self,
        path: OwnedObjectPath,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        #[zbus(signal_emitter)] emitter: zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let known = {
            let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
            let before = calls.1.len();
            calls.1.retain(|p| p != path.as_str());
            calls.1.len() != before
        };
        if !known {
            return Err(zbus::fdo::Error::UnknownObject("no such call".into()));
        }
        let _ = server.remove::<Call, _>(path.as_str()).await;
        let _ = Self::call_deleted(&emitter, path).await;
        Ok(())
    }

    #[zbus(signal)]
    async fn call_added(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        path: OwnedObjectPath,
    ) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn call_deleted(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        path: OwnedObjectPath,
    ) -> zbus::Result<()>;

    #[zbus(property)]
    fn calls(&self) -> Vec<OwnedObjectPath> {
        self.list_calls()
    }
    #[zbus(property)]
    fn emergency_only(&self) -> bool {
        false
    }
}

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
    /// Serves ModemManager on `conn` from the files in `dir`. With `dial`, a call a Linux dialer
    /// starts is handed to it as a `tel:` link; without, there is no voice interface.
    ///
    /// # Errors
    /// The files say nothing, or another service owns the name.
    pub fn serve(
        conn: zbus::blocking::Connection,
        dir: PathBuf,
        dial: Option<Dial>,
    ) -> Result<Server> {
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
            if let Some(dial) = dial {
                let voice = Voice {
                    dial,
                    calls: Mutex::new((0, Vec::new())),
                };
                os.at(MODEM_PATH, voice).map_err(ctx)?;
            }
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
    fn only_a_phone_number_becomes_a_tel_link() {
        assert_eq!(
            tel("+44 20 7946 0958").as_deref(),
            Some("tel:+442079460958")
        );
        assert_eq!(tel("*100#").as_deref(), Some("tel:*100%23"));
        assert_eq!(tel("555-0100").as_deref(), Some("tel:5550100"));
        assert_eq!(tel(""), None);
        assert_eq!(tel("+"), None);
        assert_eq!(tel("12+3"), None);
        assert_eq!(tel("5550100;ext=1"), None);
        assert_eq!(tel("tel:5550100"), None);
        assert_eq!(tel(&"1".repeat(40)), None);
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
        assert!(Server::serve(conn(addr.trim()), tmp.path().into(), None).is_err());
        write(tmp.path(), "Example Mobile\n", "2\n", "idle\n");
        let dialled = Arc::new(Mutex::new(Vec::<String>::new()));
        let dial: Dial = {
            let d = dialled.clone();
            Arc::new(move |uri: &str| {
                d.lock().unwrap().push(uri.to_string());
                Ok(())
            })
        };
        let server = Server::serve(conn(addr.trim()), tmp.path().into(), Some(dial)).unwrap();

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

        // A Linux dialer starts a call: the number goes to the host once, and the call ends here.
        let number = |n: &str| -> HashMap<&str, Value<'_>> {
            HashMap::from([("number", Value::from(n.to_string()))])
        };
        assert!(app
            .call_method(
                Some(NAME),
                MODEM_PATH,
                Some(VOICE_INTERFACE),
                "CreateCall",
                &(number("call mum"),)
            )
            .is_err());
        let call: OwnedObjectPath = app
            .call_method(
                Some(NAME),
                MODEM_PATH,
                Some(VOICE_INTERFACE),
                "CreateCall",
                &(number("+1 (555) 010-0199"),),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert!(dialled.lock().unwrap().is_empty(), "not before Start");
        app.call_method(
            Some(NAME),
            call.as_str(),
            Some(CALL_INTERFACE),
            "Start",
            &(),
        )
        .unwrap();
        assert!(app
            .call_method(
                Some(NAME),
                call.as_str(),
                Some(CALL_INTERFACE),
                "Start",
                &()
            )
            .is_err());
        assert_eq!(*dialled.lock().unwrap(), ["tel:+15550100199"]);
        app.call_method(
            Some(NAME),
            MODEM_PATH,
            Some(VOICE_INTERFACE),
            "DeleteCall",
            &(call.clone(),),
        )
        .unwrap();
        assert!(app
            .call_method(
                Some(NAME),
                call.as_str(),
                Some(CALL_INTERFACE),
                "Start",
                &()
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
