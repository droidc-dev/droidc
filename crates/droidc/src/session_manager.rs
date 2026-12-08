//! `droidc session-manager`: a stand-in for `gnome-session`'s `org.gnome.SessionManager` (#68).
//!
//! A droidc GNOME session runs `gnome-shell` without `gnome-session`, so the calls GNOME makes to the
//! session manager failed: apps' `Inhibit` (a video player keeping the screen on, GTK's
//! `gtk_application_inhibit`), Mutter's `Setenv` of the X display, the settings daemons'
//! `RegisterClient`, and the shell's "Log Out". This answers them for the one session:
//!
//! - `Inhibit`/`Uninhibit` keep inhibitors (with `org.gnome.SessionManager.Inhibitor` objects for the
//!   shell's log-out dialog) and publish their flags as `InhibitedActions`, which `droidc host-link`
//!   already turns into Android keep-awake ([`crate::awake`]). An inhibitor goes when its caller leaves
//!   the bus, as with gnome-session.
//! - `Setenv` updates the bus's activation environment (and the user manager's, when one runs), so
//!   services started later see the session's `DISPLAY`.
//! - `RegisterClient` hands out a client path; nothing is asked of clients at log-out.
//! - `Logout` ends the session: this process exits with [`LOGGED_OUT`] and the supervisor stops the
//!   session. `Shutdown` and `Reboot` are refused, like login1's power operations: Android owns those.
//! - `Renderer` is `llvmpipe` in a software-rendered session, for Settings' About page ([`renderer`]).
//!
//! An image whose own `gnome-session` owns the name keeps it; the stand-in then exits 0.

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use zbus::fdo;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{ObjectPath, OwnedObjectPath};

pub const NAME: &str = crate::awake::SESSION_MANAGER;
pub const PATH: &str = crate::awake::SESSION_MANAGER_PATH;
/// The stand-in's exit status after `Logout`: the supervisor ends the session on it.
pub const LOGGED_OUT: i32 = 64;

#[derive(Debug, Clone)]
struct Inhibitor {
    app_id: String,
    reason: String,
    flags: u32,
    xid: u32,
    /// The caller's unique bus name.
    owner: String,
}

#[derive(Default)]
struct State {
    inhibitors: HashMap<u32, Inhibitor>,
    next_cookie: u32,
    next_client: u32,
}

impl State {
    fn inhibited(&self) -> u32 {
        self.inhibitors.values().fold(0, |a, i| a | i.flags)
    }
}

type Shared = Arc<Mutex<State>>;

fn lock(s: &Shared) -> std::sync::MutexGuard<'_, State> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

fn inhibitor_path(cookie: u32) -> OwnedObjectPath {
    OwnedObjectPath::try_from(format!("{PATH}/Inhibitor{cookie}")).expect("valid path")
}

struct Manager {
    state: Shared,
    logout: Mutex<mpsc::Sender<()>>,
    renderer: &'static str,
}

#[zbus::interface(name = "org.gnome.SessionManager")]
impl Manager {
    /// Mutter tells the session its `DISPLAY` this way once Xwayland is up.
    fn setenv(&self, variable: &str, value: &str) -> fdo::Result<()> {
        if variable.is_empty() || variable.contains('=') {
            return Err(fdo::Error::InvalidArgs(format!(
                "bad variable {variable:?}"
            )));
        }
        set_activation_env(variable, value);
        Ok(())
    }

    fn get_locale(&self, _category: i32) -> String {
        ["LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .unwrap_or_else(|| "C".into())
    }

    fn initialization_error(&self, message: &str, fatal: bool) {
        eprintln!("droidc session-manager: initialization error (fatal: {fatal}): {message}");
    }

    fn register_client(&self, app_id: &str, _startup_id: &str) -> OwnedObjectPath {
        let mut s = lock(&self.state);
        s.next_client += 1;
        let _ = app_id;
        OwnedObjectPath::try_from(format!("{PATH}/Client{}", s.next_client)).expect("valid path")
    }

    fn unregister_client(&self, _client_id: ObjectPath<'_>) {}

    // The D-Bus method's four arguments, plus what zbus passes in.
    #[allow(clippy::too_many_arguments)]
    async fn inhibit(
        &self,
        app_id: String,
        toplevel_xid: u32,
        reason: String,
        flags: u32,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<u32> {
        let owner = hdr.sender().map(|s| s.to_string()).unwrap_or_default();
        let inh = Inhibitor {
            app_id,
            reason,
            flags,
            xid: toplevel_xid,
            owner,
        };
        let cookie = {
            let mut s = lock(&self.state);
            s.next_cookie = s.next_cookie.wrapping_add(1).max(1);
            let c = s.next_cookie;
            s.inhibitors.insert(c, inh.clone());
            c
        };
        let path = inhibitor_path(cookie);
        let _ = server.at(&path, InhibitorObject { inh, cookie }).await;
        Self::inhibitor_added(&emitter, path.as_ref()).await?;
        self.inhibited_actions_changed(&emitter).await?;
        Ok(cookie)
    }

    async fn uninhibit(
        &self,
        inhibit_cookie: u32,
        #[zbus(object_server)] server: &zbus::ObjectServer,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        if lock(&self.state)
            .inhibitors
            .remove(&inhibit_cookie)
            .is_none()
        {
            return Err(fdo::Error::InvalidArgs(format!(
                "no inhibitor {inhibit_cookie}"
            )));
        }
        let path = inhibitor_path(inhibit_cookie);
        let _ = server.remove::<InhibitorObject, _>(&path).await;
        Self::inhibitor_removed(&emitter, path.as_ref()).await?;
        self.inhibited_actions_changed(&emitter).await?;
        Ok(())
    }

    fn is_inhibited(&self, flags: u32) -> bool {
        lock(&self.state).inhibited() & flags != 0
    }

    fn get_inhibitors(&self) -> Vec<OwnedObjectPath> {
        let mut c: Vec<u32> = lock(&self.state).inhibitors.keys().copied().collect();
        c.sort_unstable();
        c.into_iter().map(inhibitor_path).collect()
    }

    fn get_clients(&self) -> Vec<OwnedObjectPath> {
        Vec::new()
    }

    fn is_session_running(&self) -> bool {
        true
    }

    fn is_autostart_condition_handled(&self, _condition: &str) -> bool {
        false
    }

    /// Mode 0 asks first, 1 doesn't, 2 forces; the shell has already asked by the time it calls.
    fn logout(&self, _mode: u32) {
        let _ = self.logout.lock().map(|t| t.send(()));
    }

    fn shutdown(&self) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(
            "powering off is left to Android".into(),
        ))
    }

    fn reboot(&self) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported(
            "restarting is left to Android".into(),
        ))
    }

    fn can_shutdown(&self) -> bool {
        false
    }

    fn can_reboot_to_firmware_setup(&self) -> bool {
        false
    }

    #[zbus(signal)]
    async fn inhibitor_added(emitter: &SignalEmitter<'_>, id: ObjectPath<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn inhibitor_removed(emitter: &SignalEmitter<'_>, id: ObjectPath<'_>)
        -> zbus::Result<()>;

    #[zbus(property)]
    fn session_name(&self) -> &str {
        "gnome"
    }

    #[zbus(property)]
    fn session_is_active(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn inhibited_actions(&self) -> u32 {
        lock(&self.state).inhibited()
    }

    /// See [`renderer`].
    #[zbus(property)]
    fn renderer(&self) -> &str {
        self.renderer
    }
}

/// The session's GL renderer, which gnome-session finds with a GL probe of its own: `llvmpipe` when the
/// session renders in software (Android, where Selkie sets `LIBGL_ALWAYS_SOFTWARE`), else unknown.
///
/// Settings' About page shows it as "Software Rendering". When it is empty, About instead runs
/// `gnome-control-center-print-renderer` with `g_spawn_sync` on its main thread, with only `DISPLAY`,
/// `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR`: the helper loses `LIBGL_ALWAYS_SOFTWARE`, so Mesa probes for
/// a GPU first, and as a GTK app it waits for the portal, 25 s when the portal doesn't answer. Settings
/// stops responding meanwhile (#303). With a GPU the helper sees what Settings would, so it is left to it.
pub fn renderer(var: impl Fn(&str) -> Option<String>) -> &'static str {
    if crate::soft_render::software_rendering(var) {
        "llvmpipe"
    } else {
        ""
    }
}

struct InhibitorObject {
    inh: Inhibitor,
    cookie: u32,
}

#[zbus::interface(name = "org.gnome.SessionManager.Inhibitor")]
impl InhibitorObject {
    fn get_app_id(&self) -> String {
        self.inh.app_id.clone()
    }

    fn get_client_id(&self) -> OwnedObjectPath {
        OwnedObjectPath::try_from("/").expect("valid path")
    }

    fn get_reason(&self) -> String {
        self.inh.reason.clone()
    }

    fn get_flags(&self) -> u32 {
        self.inh.flags
    }

    fn get_toplevel_xid(&self) -> u32 {
        self.inh.xid
    }

    fn get_cookie(&self) -> u32 {
        self.cookie
    }
}

/// `Setenv` passed on: to the bus's activation environment, and to the user manager's if one runs.
fn set_activation_env(variable: &str, value: &str) {
    let Ok(c) = zbus::blocking::Connection::session() else {
        return;
    };
    let env: HashMap<&str, &str> = HashMap::from([(variable, value)]);
    if let Err(e) = c.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "UpdateActivationEnvironment",
        &(env,),
    ) {
        eprintln!("warn: session-manager: activation environment: {e}");
    }
    // Absent without `systemd --user`; that's fine.
    let _ = c.call_method(
        Some("org.freedesktop.systemd1"),
        "/org/freedesktop/systemd1",
        Some("org.freedesktop.systemd1.Manager"),
        "SetEnvironment",
        &(vec![format!("{variable}={value}")],),
    );
}

/// The stand-in on `conn`: the manager object, the name, and a watcher that drops the inhibitors of
/// callers that leave the bus. The receiver fires on `Logout`.
pub fn serve(conn: &zbus::blocking::Connection) -> Result<mpsc::Receiver<()>> {
    serve_with(conn, renderer(|k| std::env::var(k).ok()))
}

fn serve_with(
    conn: &zbus::blocking::Connection,
    renderer: &'static str,
) -> Result<mpsc::Receiver<()>> {
    let ctx = |e: zbus::Error| Error::internal(format!("session-manager: {e}"));
    let state: Shared = Shared::default();
    let (tx, rx) = mpsc::channel();
    crate::dbus_properties::at(
        &conn.object_server(),
        PATH,
        Manager {
            state: Arc::clone(&state),
            logout: Mutex::new(tx),
            renderer,
        },
    )
    .map_err(ctx)?;
    use zbus::fdo::RequestNameFlags as F;
    match conn.request_name_with_flags(NAME, F::DoNotQueue.into()) {
        Ok(fdo::RequestNameReply::PrimaryOwner) => {}
        Ok(_) | Err(zbus::Error::NameTaken) => {
            return Err(Error::new(
                crate::error::ErrorKind::Locked,
                format!("{NAME} is already owned"),
            ))
        }
        Err(e) => return Err(ctx(e)),
    }
    let proxy = zbus::blocking::fdo::DBusProxy::new(conn).map_err(ctx)?;
    // Subscribed before the name is announced as served, so no departure is missed.
    let changes = proxy.receive_name_owner_changed().map_err(ctx)?;
    let watch_conn = conn.clone();
    std::thread::spawn(move || {
        let _proxy = proxy;
        for sig in changes {
            let Ok(args) = sig.args() else { continue };
            if args.new_owner().is_some() || !args.name().starts_with(':') {
                continue;
            }
            let gone = args.name().to_string();
            drop_inhibitors_of(&watch_conn, &state, &gone);
        }
    });
    Ok(rx)
}

fn drop_inhibitors_of(conn: &zbus::blocking::Connection, state: &Shared, owner: &str) {
    let cookies: Vec<u32> = {
        let mut s = lock(state);
        let c: Vec<u32> = s
            .inhibitors
            .iter()
            .filter(|(_, i)| i.owner == owner)
            .map(|(c, _)| *c)
            .collect();
        for k in &c {
            s.inhibitors.remove(k);
        }
        c
    };
    if cookies.is_empty() {
        return;
    }
    let os = conn.object_server();
    for c in &cookies {
        let path = inhibitor_path(*c);
        let _ = os.remove::<InhibitorObject, _>(&path);
        if let Ok(e) = SignalEmitter::new(conn.inner(), PATH) {
            let _ = zbus::block_on(Manager::inhibitor_removed(&e, path.as_ref()));
        }
    }
    if let Ok(iface) = os.interface::<_, Manager>(PATH) {
        let _ = zbus::block_on(
            iface
                .get()
                .inhibited_actions_changed(iface.signal_emitter()),
        );
    }
}

/// `droidc session-manager`: serve on the session bus until `Logout`, then exit [`LOGGED_OUT`].
pub fn run() -> Result<i32> {
    let conn = zbus::blocking::Connection::session()
        .map_err(|e| Error::internal(format!("session bus: {e}")))?;
    let logout = match serve(&conn) {
        Ok(rx) => rx,
        Err(e) if e.kind == crate::error::ErrorKind::Locked => {
            eprintln!("droidc session-manager: {e}; leaving it in charge");
            return Ok(0);
        }
        Err(e) => return Err(e),
    };
    // Every sender is in the manager, which lives as long as the connection.
    let _ = logout.recv();
    eprintln!("droidc session-manager: log out");
    Ok(LOGGED_OUT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::time::Duration;

    fn call<R: serde::de::DeserializeOwned + zbus::zvariant::Type>(
        c: &zbus::blocking::Connection,
        method: &str,
        args: &(impl serde::Serialize + zbus::zvariant::DynamicType),
    ) -> zbus::Result<R> {
        c.call_method(Some(NAME), PATH, Some(NAME), method, args)?
            .body()
            .deserialize()
    }

    fn inhibited(c: &zbus::blocking::Connection) -> u32 {
        let p = zbus::blocking::fdo::PropertiesProxy::builder(c)
            .destination(NAME)
            .unwrap()
            .path(PATH)
            .unwrap()
            .build()
            .unwrap();
        let v = p
            .get(
                zbus::names::InterfaceName::try_from(NAME).unwrap(),
                "InhibitedActions",
            )
            .unwrap();
        u32::try_from(v).unwrap()
    }

    #[test]
    fn renderer_is_llvmpipe_in_a_software_session_only() {
        let r = |vars: &[(&str, &str)]| {
            let vars: HashMap<String, String> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            renderer(move |k| vars.get(k).cloned())
        };
        assert_eq!(r(&[("LIBGL_ALWAYS_SOFTWARE", "1")]), "llvmpipe");
        assert_eq!(r(&[("GALLIUM_DRIVER", "llvmpipe")]), "llvmpipe");
        assert_eq!(r(&[("LIBGL_ALWAYS_SOFTWARE", "0")]), "");
        assert_eq!(r(&[]), "");
    }

    #[test]
    fn inhibits_and_logs_out_on_a_bus() {
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
        let conn = || {
            zbus::blocking::connection::Builder::address(addr.trim())
                .unwrap()
                .build()
                .unwrap()
        };
        let server = conn();
        let logout = serve_with(&server, "llvmpipe").unwrap();
        assert_eq!(
            serve(&conn()).unwrap_err().kind,
            crate::error::ErrorKind::Locked,
            "one owner"
        );

        let app = conn();
        let all = crate::dbus_properties::get_all(&app, NAME, PATH);
        assert!(all.contains_key("SessionIsActive"), "{all:?}");
        // in the GetAll Settings' proxy loads, so its About page doesn't run its GL helper (#303)
        assert_eq!(
            String::try_from(all["Renderer"].try_clone().unwrap()).unwrap(),
            "llvmpipe"
        );
        let cookie: u32 = call(
            &app,
            "Inhibit",
            &("org.example.Video", 0u32, "Playing", 8u32),
        )
        .unwrap();
        let other: u32 = call(
            &app,
            "Inhibit",
            &("org.example.Copy", 0u32, "Copying", 4u32),
        )
        .unwrap();
        assert_ne!(cookie, other);
        assert_eq!(inhibited(&app), 12);
        assert!(call::<bool>(&app, "IsInhibited", &(8u32,)).unwrap());
        let paths: Vec<OwnedObjectPath> = call(&app, "GetInhibitors", &()).unwrap();
        assert_eq!(paths.len(), 2);
        let reason: String = app
            .call_method(
                Some(NAME),
                paths[0].as_str(),
                Some("org.gnome.SessionManager.Inhibitor"),
                "GetReason",
                &(),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(reason, "Playing");
        call::<()>(&app, "Uninhibit", &(cookie,)).unwrap();
        assert_eq!(inhibited(&app), 4);
        assert!(call::<()>(&app, "Uninhibit", &(cookie,)).is_err(), "twice");

        // the caller leaves: its inhibitor goes with it
        drop(app);
        let watcher = conn();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while inhibited(&watcher) != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(inhibited(&watcher), 0);

        // gsd-* and Mutter
        let client: OwnedObjectPath = call(&watcher, "RegisterClient", &("gsd-color", "")).unwrap();
        assert!(client
            .as_str()
            .starts_with("/org/gnome/SessionManager/Client"));
        call::<()>(&watcher, "Setenv", &("DROIDC_TEST_SM", "1")).unwrap();
        assert!(call::<()>(&watcher, "Setenv", &("A=B", "1")).is_err());
        assert!(call::<bool>(&watcher, "IsSessionRunning", &()).unwrap());
        assert!(!call::<bool>(&watcher, "CanShutdown", &()).unwrap());
        assert!(call::<()>(&watcher, "Shutdown", &()).is_err());

        assert!(logout.try_recv().is_err());
        call::<()>(&watcher, "Logout", &(1u32,)).unwrap();
        assert!(logout.recv_timeout(Duration::from_secs(5)).is_ok());

        drop(server);
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
}
