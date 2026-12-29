//! `org.freedesktop.systemd1` for [`crate::manager`]: how `systemctl --user` and programs on the
//! session bus start, stop and look at the units rookery's manager runs.
//!
//! The manager's runner lives on one thread. A method here sends it a [`Request`] and wakes it
//! (see `Runner::step_with`), then waits for its answer; what the properties show is a copy the
//! manager refreshes after every step ([`Views`]).
//!
//! It is served two ways, both only where the image's own `systemd --user` isn't: under the name
//! on the session bus, and on `$XDG_RUNTIME_DIR/systemd/private`, the socket `systemctl --user`
//! connects to directly.
//!
//! A part of the interface, enough for `systemctl --user start|stop|restart|is-active|list-units`
//! and for a program that starts a unit and waits for its job: `StartUnit` and its kin, `GetUnit`,
//! `LoadUnit`, `ListUnits`, `ListUnitsByPatterns`, `ResetFailed`, `JobNew` and `JobRemoved`, and a
//! unit's `Id`, `Description`, `LoadState`, `ActiveState` and `SubState`. `Reload` answers and
//! does nothing: a unit is read when it is first asked for. No transient units, no `enable`.
//! A unit has an object once the manager has read it; `systemctl is-active` on one that was never
//! asked for is told there is no such object, where systemd would say `inactive`.

use rookery::job::JobType;
use std::collections::{BTreeMap, HashSet};
use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath};

pub const NAME: &str = "org.freedesktop.systemd1";
pub const PATH: &str = "/org/freedesktop/systemd1";
/// How long a method waits for the manager's thread.
const ANSWER: Duration = Duration::from_secs(20);
const MAX_UNIT_OBJECTS: usize = 4096;

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.systemd1")]
pub enum UnitError {
    #[zbus(error)]
    ZBus(zbus::Error),
    NoSuchUnit(String),
    LoadFailed(String),
    /// The request couldn't be planned.
    TransactionIsDestructive(String),
}

/// What a bus method asks of the manager's thread.
pub enum Request {
    /// Queue `ty` for `unit` in job mode `mode`; the answer is the job's id.
    Job {
        unit: String,
        ty: JobType,
        mode: String,
        reply: mpsc::Sender<Result<u32, UnitError>>,
    },
    /// Read `unit` if it isn't known yet.
    Load {
        unit: String,
        reply: mpsc::Sender<Result<(), UnitError>>,
    },
    /// `systemctl reset-failed`, for one unit or all.
    ResetFailed(Option<String>),
}

/// A unit as the bus shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitView {
    pub description: String,
    pub load_state: String,
    pub active_state: String,
    pub sub_state: String,
}

pub type Views = Arc<Mutex<BTreeMap<String, UnitView>>>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// sd-bus's label escaping: anything but letters and digits, and a leading digit, as `_xx`.
#[must_use]
pub fn escape(name: &str) -> String {
    if name.is_empty() {
        return "_".into();
    }
    let mut out = String::with_capacity(name.len());
    for (i, b) in name.bytes().enumerate() {
        if b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()) {
            out.push(b as char);
        } else {
            out.push_str(&format!("_{b:02x}"));
        }
    }
    out
}

#[must_use]
pub fn unit_path(name: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(format!("{PATH}/unit/{}", escape(name))).expect("an escaped label")
}

#[must_use]
pub fn job_path(id: u32) -> OwnedObjectPath {
    OwnedObjectPath::try_from(format!("{PATH}/job/{id}")).expect("a number")
}

/// A shell-style pattern of `*` and `?`, as `systemctl list-units 'foo*'` sends.
#[must_use]
pub fn glob(pattern: &str, text: &str) -> bool {
    fn at(p: &[u8], t: &[u8]) -> bool {
        match p.split_first() {
            None => t.is_empty(),
            Some((b'*', rest)) => (0..=t.len()).any(|i| at(rest, &t[i..])),
            Some((b'?', rest)) => !t.is_empty() && at(rest, &t[1..]),
            Some((c, rest)) => t.first() == Some(c) && at(rest, &t[1..]),
        }
    }
    pattern.len() <= 256 && at(pattern.as_bytes(), text.as_bytes())
}

/// The bus's side of the manager, shared by every connection it is served on.
pub struct Front {
    tx: Mutex<mpsc::Sender<Request>>,
    wake: UnixStream,
    pub views: Views,
    /// Each connection it is served on, with the units that have an object there.
    conns: Mutex<Vec<(zbus::Connection, HashSet<String>)>>,
}

/// A front, and for the manager's thread what it reads requests from and the descriptor that
/// becomes readable when there is one.
pub fn front() -> std::io::Result<(Arc<Front>, mpsc::Receiver<Request>, UnixStream)> {
    let (tx, rx) = mpsc::channel();
    let (wake, woken) = UnixStream::pair()?;
    wake.set_nonblocking(true)?;
    woken.set_nonblocking(true)?;
    Ok((
        Arc::new(Front {
            tx: Mutex::new(tx),
            wake,
            views: Views::default(),
            conns: Mutex::new(Vec::new()),
        }),
        rx,
        woken,
    ))
}

impl Front {
    fn send(&self, request: Request) -> Result<(), UnitError> {
        lock(&self.tx)
            .send(request)
            .map_err(|_| UnitError::LoadFailed("the manager stopped".into()))?;
        // Full means it is woken already.
        let _ = (&self.wake).write(b"x");
        Ok(())
    }

    fn ask<T>(
        &self,
        make: impl FnOnce(mpsc::Sender<Result<T, UnitError>>) -> Request,
    ) -> Result<T, UnitError> {
        let (reply, answer) = mpsc::channel();
        self.send(make(reply))?;
        answer
            .recv_timeout(ANSWER)
            .map_err(|_| UnitError::LoadFailed("the manager didn't answer".into()))?
    }

    /// Serves the manager's object on `conn` and remembers it for the signals.
    ///
    /// # Errors
    /// The object couldn't be put on the connection.
    pub fn attach(self: &Arc<Self>, conn: &zbus::blocking::Connection) -> zbus::Result<()> {
        // `systemctl` reads properties with `GetAll("")`, which zbus's own `Properties` refuses.
        crate::dbus_properties::at(&conn.object_server(), PATH, self.manager())?;
        self.keep(conn, HashSet::new());
        Ok(())
    }

    fn manager(self: &Arc<Self>) -> Manager {
        Manager {
            front: self.clone(),
        }
    }

    fn unit(&self, name: &str) -> Unit {
        Unit {
            name: name.to_string(),
            views: self.views.clone(),
        }
    }

    fn keep(&self, conn: &zbus::blocking::Connection, served: HashSet<String>) {
        lock(&self.conns).push((conn.inner().clone(), served));
        self.sync_units();
    }

    /// Gives every known unit its object on every connection: `systemctl` works a unit's path
    /// out for itself and asks there without asking for the path first.
    pub fn sync_units(&self) {
        let names: Vec<String> = lock(&self.views).keys().cloned().collect();
        for (conn, served) in lock(&self.conns).iter_mut() {
            for name in &names {
                if served.len() >= MAX_UNIT_OBJECTS {
                    break;
                }
                if served.insert(name.clone()) {
                    let _ = zbus::block_on(crate::dbus_properties::serve_at(
                        conn.object_server(),
                        unit_path(name),
                        self.unit(name),
                    ));
                }
            }
        }
    }

    fn each(&self, mut f: impl FnMut(&SignalEmitter<'_>) -> zbus::Result<()>) {
        // A connection that is gone (a `systemctl` that finished) is forgotten.
        lock(&self.conns).retain(|(c, _)| match SignalEmitter::new(c, PATH) {
            Ok(e) => f(&e).is_ok(),
            Err(_) => false,
        });
    }

    pub fn job_new(&self, id: u32, unit: &str) {
        let path = job_path(id);
        self.each(|e| zbus::block_on(Manager::job_new(e, id, ObjectPath::from(&path), unit)));
    }

    /// `result` is systemd's word: `done`, `failed`, `canceled`, `dependency`, `timeout`,
    /// `skipped` or `assert`.
    pub fn job_removed(&self, id: u32, unit: &str, result: &str) {
        let path = job_path(id);
        self.each(|e| {
            zbus::block_on(Manager::job_removed(
                e,
                id,
                ObjectPath::from(&path),
                unit,
                result,
            ))
        });
    }
}

/// A row of `ListUnits`: name, description, load, active and sub state, what it follows, its
/// object, and its queued job (id, type, object), of which there is never one to show.
pub type UnitRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

fn row(name: &str, v: &UnitView) -> UnitRow {
    (
        name.to_string(),
        v.description.clone(),
        v.load_state.clone(),
        v.active_state.clone(),
        v.sub_state.clone(),
        String::new(),
        unit_path(name),
        0,
        String::new(),
        OwnedObjectPath::try_from("/").expect("the root path"),
    )
}

struct Manager {
    front: Arc<Front>,
}

impl Manager {
    /// Gives `unit` its object on this connection now, ahead of [`Front::sync_units`]: the
    /// caller is about to ask there. One that is there already stays.
    async fn serve(&self, server: &zbus::ObjectServer, unit: &str) -> OwnedObjectPath {
        let path = unit_path(unit);
        let _ = crate::dbus_properties::serve_at(server, &path, self.front.unit(unit)).await;
        path
    }

    async fn job(
        &self,
        server: &zbus::ObjectServer,
        unit: &str,
        mode: &str,
        ty: JobType,
    ) -> Result<OwnedObjectPath, UnitError> {
        let (unit_, mode) = (unit.to_string(), mode.to_string());
        let id = self.front.ask(|reply| Request::Job {
            unit: unit_,
            ty,
            mode,
            reply,
        })?;
        self.serve(server, unit).await;
        Ok(job_path(id))
    }
}

#[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
impl Manager {
    async fn start_unit(
        &self,
        name: &str,
        mode: &str,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> Result<OwnedObjectPath, UnitError> {
        self.job(server, name, mode, JobType::Start).await
    }

    async fn stop_unit(
        &self,
        name: &str,
        mode: &str,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> Result<OwnedObjectPath, UnitError> {
        self.job(server, name, mode, JobType::Stop).await
    }

    async fn restart_unit(
        &self,
        name: &str,
        mode: &str,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> Result<OwnedObjectPath, UnitError> {
        self.job(server, name, mode, JobType::Restart).await
    }

    async fn try_restart_unit(
        &self,
        name: &str,
        mode: &str,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> Result<OwnedObjectPath, UnitError> {
        self.job(server, name, mode, JobType::TryRestart).await
    }

    async fn reload_unit(
        &self,
        name: &str,
        mode: &str,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> Result<OwnedObjectPath, UnitError> {
        self.job(server, name, mode, JobType::Reload).await
    }

    async fn reload_or_restart_unit(
        &self,
        name: &str,
        mode: &str,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> Result<OwnedObjectPath, UnitError> {
        self.job(server, name, mode, JobType::ReloadOrRestart).await
    }

    /// The unit's object, if the manager has read it.
    async fn get_unit(
        &self,
        name: &str,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> Result<OwnedObjectPath, UnitError> {
        let known = lock(&self.front.views)
            .get(name)
            .is_some_and(|v| v.load_state != "not-found");
        if !known {
            return Err(UnitError::NoSuchUnit(format!("Unit {name} not loaded.")));
        }
        Ok(self.serve(server, name).await)
    }

    /// Reads the unit if need be. One that isn't there still has an object, `not-found`.
    async fn load_unit(
        &self,
        name: &str,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> Result<OwnedObjectPath, UnitError> {
        let unit = name.to_string();
        match self.front.ask(|reply| Request::Load { unit, reply }) {
            Ok(()) | Err(UnitError::NoSuchUnit(_)) => Ok(self.serve(server, name).await),
            Err(e) => Err(e),
        }
    }

    fn list_units(&self) -> Vec<UnitRow> {
        lock(&self.front.views)
            .iter()
            .filter(|(_, v)| v.load_state != "not-found" || v.active_state != "inactive")
            .map(|(n, v)| row(n, v))
            .collect()
    }

    fn list_units_filtered(&self, states: Vec<String>) -> Vec<UnitRow> {
        self.list_units_by_patterns(states, Vec::new())
    }

    fn list_units_by_patterns(&self, states: Vec<String>, patterns: Vec<String>) -> Vec<UnitRow> {
        lock(&self.front.views)
            .iter()
            .filter(|(n, v)| {
                (states.is_empty()
                    || [&v.load_state, &v.active_state, &v.sub_state]
                        .iter()
                        .any(|s| states.contains(s)))
                    && (patterns.is_empty() || patterns.iter().any(|p| glob(p, n)))
            })
            .map(|(n, v)| row(n, v))
            .collect()
    }

    fn reset_failed(&self) -> Result<(), UnitError> {
        self.front.send(Request::ResetFailed(None))
    }

    fn reset_failed_unit(&self, name: &str) -> Result<(), UnitError> {
        self.front
            .send(Request::ResetFailed(Some(name.to_string())))
    }

    /// Signals go to everyone; there is nothing to turn on.
    fn subscribe(&self) {}
    fn unsubscribe(&self) {}
    /// A unit is read when it is first asked for; what is loaded stays as it was read.
    fn reload(&self) {}

    #[zbus(property)]
    fn version(&self) -> String {
        format!("rookery (droidc {})", crate::VERSION)
    }

    #[zbus(property)]
    fn features(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn system_state(&self) -> String {
        "running".into()
    }

    #[zbus(signal)]
    async fn job_new(
        emitter: &SignalEmitter<'_>,
        id: u32,
        job: ObjectPath<'_>,
        unit: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn job_removed(
        emitter: &SignalEmitter<'_>,
        id: u32,
        job: ObjectPath<'_>,
        unit: &str,
        result: &str,
    ) -> zbus::Result<()>;
}

struct Unit {
    name: String,
    views: Views,
}

impl Unit {
    fn view(&self) -> UnitView {
        lock(&self.views)
            .get(&self.name)
            .cloned()
            .unwrap_or_else(|| UnitView {
                description: self.name.clone(),
                load_state: "not-found".into(),
                active_state: "inactive".into(),
                sub_state: "dead".into(),
            })
    }
}

#[zbus::interface(name = "org.freedesktop.systemd1.Unit")]
impl Unit {
    #[zbus(property)]
    fn id(&self) -> String {
        self.name.clone()
    }

    #[zbus(property)]
    fn names(&self) -> Vec<String> {
        vec![self.name.clone()]
    }

    #[zbus(property)]
    fn description(&self) -> String {
        self.view().description
    }

    #[zbus(property)]
    fn load_state(&self) -> String {
        self.view().load_state
    }

    #[zbus(property)]
    fn active_state(&self) -> String {
        self.view().active_state
    }

    #[zbus(property)]
    fn sub_state(&self) -> String {
        self.view().sub_state
    }

    #[zbus(property)]
    fn need_daemon_reload(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn unit_file_state(&self) -> String {
        String::new()
    }

    #[zbus(property)]
    fn can_start(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_stop(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn triggered_by(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Takes the name on the session bus, unless a manager already has it.
///
/// # Errors
/// The bus refused, or the name is taken.
pub fn serve_on_bus(front: &Arc<Front>, conn: &zbus::blocking::Connection) -> zbus::Result<()> {
    front.attach(conn)?;
    use zbus::fdo::RequestNameFlags as F;
    match conn.request_name_with_flags(NAME, F::DoNotQueue.into())? {
        zbus::fdo::RequestNameReply::PrimaryOwner => Ok(()),
        _ => Err(zbus::Error::Failure(format!(
            "{NAME} is owned by another manager"
        ))),
    }
}

/// Listens on `socket` (`$XDG_RUNTIME_DIR/systemd/private`) and serves every connection made to
/// it, peer to peer, on a thread of its own. Nothing is listened on where something answers
/// there already.
///
/// # Errors
/// The socket couldn't be made.
pub fn serve_private(front: &Arc<Front>, socket: &std::path::Path) -> std::io::Result<()> {
    if UnixStream::connect(socket).is_ok() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "a manager answers there already",
        ));
    }
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(socket);
    let listener = std::os::unix::net::UnixListener::bind(socket)?;
    let front = front.clone();
    std::thread::Builder::new()
        .name("systemd-private".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let names: Vec<String> = lock(&front.views)
                    .keys()
                    .take(MAX_UNIT_OBJECTS)
                    .cloned()
                    .collect();
                // The object is there before the connection reads its first message: a caller
                // sends its request as soon as it is let in.
                let made = zbus::connection::Builder::async_io_unix_stream(stream)
                    .server(zbus::Guid::generate())
                    .map(zbus::connection::Builder::p2p)
                    // Calls wait until `answer` below: `cover` takes an object's `Properties` away
                    // for a moment, and the caller may ask right then.
                    .map(|b| b.internal_executor(false))
                    .and_then(|b| b.serve_at(PATH, front.manager()))
                    .and_then(|mut b| {
                        for name in &names {
                            b = b.serve_at(unit_path(name), front.unit(name))?;
                        }
                        Ok(b)
                    })
                    .and_then(|b| zbus::block_on(b.build()))
                    .map(zbus::blocking::Connection::from);
                match made {
                    Ok(c) => {
                        let server = c.object_server();
                        let _ = crate::dbus_properties::cover::<Manager, _>(&server, PATH);
                        for name in &names {
                            let _ =
                                crate::dbus_properties::cover::<Unit, _>(&server, unit_path(name));
                        }
                        front.keep(&c, names.into_iter().collect());
                        if let Err(e) = answer(&c) {
                            eprintln!("warn: user manager: a thread for the private socket: {e}");
                        }
                    }
                    Err(e) => {
                        eprintln!("warn: user manager: a connection to the private socket: {e}");
                    }
                }
            }
        })?;
    Ok(())
}

/// Answers the calls on `conn`, built without zbus's own thread for that, until it is closed.
fn answer(conn: &zbus::blocking::Connection) -> std::io::Result<()> {
    let executor = conn.inner().executor().clone();
    std::thread::Builder::new()
        .name("systemd-private-conn".into())
        .spawn(move || {
            zbus::block_on(async {
                while !executor.is_empty() {
                    executor.tick().await;
                }
            });
        })?;
    Ok(())
}

/// systemd's word for how a job ended.
#[must_use]
pub fn result_word(r: &rookery::executor::JobResult) -> &'static str {
    use rookery::executor::JobResult as R;
    match r {
        R::Done => "done",
        R::Failed => "failed",
        R::Canceled => "canceled",
        R::Dependency => "dependency",
        R::Timeout => "timeout",
        R::Skipped => "skipped",
        R::Assert => "assert",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_names_become_paths_as_sd_bus_writes_them() {
        assert_eq!(escape("foo.service"), "foo_2eservice");
        assert_eq!(escape("a-b@1.timer"), "a_2db_401_2etimer");
        assert_eq!(escape("9lives.target"), "_39lives_2etarget");
        assert_eq!(escape(""), "_");
        assert_eq!(
            unit_path("foo.service").as_str(),
            "/org/freedesktop/systemd1/unit/foo_2eservice"
        );
        assert_eq!(job_path(7).as_str(), "/org/freedesktop/systemd1/job/7");
    }

    /// `systemctl --user status` reads the manager with `GetAll("")`; zbus's own `Properties`
    /// answers that with "Invalid interface name", which is what a watch's terminal showed.
    #[test]
    fn the_manager_answers_properties_read_without_an_interface_name() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("private");
        let (front, _requests, _woken) = front().unwrap();
        serve_private(&front, &socket).unwrap();
        let client = zbus::blocking::connection::Builder::async_io_unix_stream(
            UnixStream::connect(&socket).unwrap(),
        )
        .p2p()
        .build()
        .unwrap();
        // The first call must do: `systemctl` makes one, and takes an error for an answer.
        let all: std::collections::HashMap<String, zbus::zvariant::OwnedValue> = client
            .call_method(
                None::<&str>,
                PATH,
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("",),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(
            all.get("SystemState")
                .and_then(|v| String::try_from(v.clone()).ok())
                .as_deref(),
            Some("running"),
            "{all:?}"
        );
        assert!(all.contains_key("Version"));
    }

    /// `systemctl is-active` asks a unit's object as soon as it is let in. While the units'
    /// `Properties` were being replaced it was told "Unknown interface
    /// 'org.freedesktop.DBus.Properties'", and a session that watches its compositor that way ended.
    #[test]
    fn a_unit_answers_the_first_call_on_a_new_private_connection() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("private");
        let (front, _requests, _woken) = front().unwrap();
        let names: Vec<String> = (0..100).map(|i| format!("u{i}.service")).collect();
        for name in &names {
            lock(&front.views).insert(name.clone(), UnitView::default());
        }
        serve_private(&front, &socket).unwrap();
        for name in names.iter().cycle().take(300) {
            let client = zbus::blocking::connection::Builder::async_io_unix_stream(
                UnixStream::connect(&socket).unwrap(),
            )
            .p2p()
            .build()
            .unwrap();
            let reply = client.call_method(
                None::<&str>,
                unit_path(name),
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("",),
            );
            assert!(reply.is_ok(), "{name}: {reply:?}");
        }
    }

    #[test]
    fn patterns_match_as_the_shell_s_do() {
        assert!(glob("*.timer", "a.timer"));
        assert!(glob("foo*", "foo.service"));
        assert!(glob("f?o.service", "foo.service"));
        assert!(glob("*", ""));
        assert!(!glob("*.timer", "a.service"));
        assert!(!glob("foo", "foo.service"));
        assert!(!glob("?", ""));
    }
}
