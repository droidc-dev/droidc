//! Portal starts over a real session bus, with a user manager played by the test (#305): the bus runs
//! `droidc portal-start`, which has the manager start the right unit, and tells the caller at once when
//! that unit doesn't take the name. tests/portals.sh does the same with real portals in a guest.
//!
//! Needs `dbus-daemon`; skipped without it.

use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath};

const GTK: &str = "org.freedesktop.impl.portal.desktop.gtk";
const UNIT: &str = "xdg-desktop-portal-gtk.service";
const OUTSIDE: &str = "droidc-outside-session-xdg-desktop-portal-gtk.service";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_UNIT: &str = "xdg-desktop-portal.service";
const PORTAL_OUTSIDE: &str = "droidc-outside-session-xdg-desktop-portal.service";

/// The name that `unit` takes.
fn name_of(unit: &str) -> &'static str {
    if [PORTAL_UNIT, PORTAL_OUTSIDE].contains(&unit) {
        PORTAL
    } else {
        GTK
    }
}

/// What the manager does with a unit it is asked to start.
#[derive(Clone, Copy, PartialEq)]
enum Does {
    /// Runs and takes the backend's name.
    Run,
    /// Exits with an error.
    Fail,
    /// Is skipped, by a condition say.
    Skip,
}

#[derive(Default)]
struct Units {
    does: HashMap<String, Does>,
    state: HashMap<String, (&'static str, u64)>,
    started: Vec<String>,
    stopped: Vec<String>,
    restarted: Vec<String>,
    env: Vec<String>,
}

type Shared = Arc<Mutex<Units>>;

fn monotonic_us() -> u64 {
    let up = std::fs::read_to_string("/proc/uptime").unwrap();
    let secs: f64 = up.split_whitespace().next().unwrap().parse().unwrap();
    (secs * 1e6) as u64
}

struct Manager(Shared);

#[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
impl Manager {
    async fn start_unit(
        &self,
        name: String,
        _mode: String,
        #[zbus(connection)] c: &zbus::Connection,
    ) -> OwnedObjectPath {
        let does = {
            let mut u = self.0.lock().unwrap();
            u.started.push(name.clone());
            u.does.get(&name).copied().unwrap_or(Does::Fail)
        };
        if does == Does::Run {
            c.request_name(name_of(&name)).await.unwrap();
        }
        let state = match does {
            Does::Run => "active",
            Does::Fail => "failed",
            Does::Skip => "inactive",
        };
        self.0
            .lock()
            .unwrap()
            .state
            .insert(name, (state, monotonic_us()));
        ObjectPath::try_from("/org/freedesktop/systemd1/job/1")
            .unwrap()
            .into()
    }

    async fn stop_unit(
        &self,
        name: String,
        _mode: String,
        #[zbus(connection)] c: &zbus::Connection,
    ) -> OwnedObjectPath {
        let _ = c.release_name(name_of(&name)).await;
        let mut u = self.0.lock().unwrap();
        u.state.insert(name.clone(), ("inactive", monotonic_us()));
        u.stopped.push(name);
        ObjectPath::try_from("/org/freedesktop/systemd1/job/2")
            .unwrap()
            .into()
    }

    fn try_restart_unit(&self, name: String, _mode: String) -> OwnedObjectPath {
        std::thread::sleep(Duration::from_millis(300));
        self.0.lock().unwrap().restarted.push(name);
        ObjectPath::try_from("/org/freedesktop/systemd1/job/3")
            .unwrap()
            .into()
    }

    fn reset_failed_unit(&self, name: String) {
        // As systemd: only a unit that has failed is reset, not one that is about to have.
        if let Some(s) = self.0.lock().unwrap().state.get_mut(&name) {
            if s.0 == "failed" {
                s.0 = "inactive";
            }
        }
    }

    async fn load_unit(
        &self,
        name: String,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> OwnedObjectPath {
        let which = name.replace(['-', '.'], "_");
        let path = ObjectPath::try_from(format!("/org/freedesktop/systemd1/unit/{which}")).unwrap();
        let _ = server.at(&path, Unit(self.0.clone(), name)).await;
        path.into()
    }

    #[allow(clippy::type_complexity)] // systemd's own signature
    fn list_jobs(
        &self,
    ) -> Vec<(
        u32,
        String,
        String,
        String,
        OwnedObjectPath,
        OwnedObjectPath,
    )> {
        Vec::new()
    }

    #[zbus(property)]
    fn environment(&self) -> Vec<String> {
        self.0.lock().unwrap().env.clone()
    }
}

struct Unit(Shared, String);

#[zbus::interface(name = "org.freedesktop.systemd1.Unit")]
impl Unit {
    #[zbus(property)]
    fn active_state(&self) -> String {
        let u = self.0.lock().unwrap();
        u.state.get(&self.1).map_or("inactive", |s| s.0).into()
    }

    #[zbus(property)]
    fn inactive_enter_timestamp_monotonic(&self) -> u64 {
        self.0.lock().unwrap().state.get(&self.1).map_or(0, |s| s.1)
    }
}

struct Guest {
    dir: tempfile::TempDir,
    bus: Child,
    units: Shared,
    /// The manager's connection, which also plays the backend.
    manager: Option<Connection>,
    app: Connection,
}

impl Drop for Guest {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", self.bus.id())])
            .status();
        let _ = self.bus.wait();
    }
}

fn connect(run: &Path) -> Connection {
    zbus::blocking::connection::Builder::address(
        format!("unix:path={}", run.join("bus").display()).as_str(),
    )
    .unwrap()
    .method_timeout(Duration::from_secs(20))
    .build()
    .unwrap()
}

impl Guest {
    fn run(&self) -> PathBuf {
        self.dir.path().join("run")
    }

    /// An image with the portal and the GTK backend, on a bus that asks droidc for them.
    fn new(env: &[&str], does: &[(&str, Does)]) -> Option<Guest> {
        let found = std::env::var_os("PATH")
            .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("dbus-daemon").is_file()));
        if !found {
            eprintln!("skipped: needs dbus-daemon");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let (run, data) = (dir.path().join("run"), dir.path().join("data"));
        std::fs::create_dir_all(data.join("dbus-1/services")).unwrap();
        for (name, unit) in [(GTK, UNIT), (PORTAL, PORTAL_UNIT)] {
            std::fs::write(
                data.join(format!("dbus-1/services/{name}.service")),
                format!("[D-BUS Service]\nName={name}\nExec=/bin/false\nSystemdService={unit}\n"),
            )
            .unwrap();
        }
        std::fs::create_dir_all(&run).unwrap();
        droidc::portal_start::offer(
            &run,
            std::slice::from_ref(&data),
            Path::new(env!("CARGO_BIN_EXE_droidc")),
        )
        .unwrap();
        let bus = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile"])
            .arg(format!("--address=unix:path={}", run.join("bus").display()))
            .env("XDG_RUNTIME_DIR", &run)
            .env("XDG_DATA_HOME", &data)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while std::os::unix::net::UnixStream::connect(run.join("bus")).is_err() {
            assert!(Instant::now() < deadline, "no bus");
            std::thread::sleep(Duration::from_millis(20));
        }
        let units = Shared::default();
        {
            let mut u = units.lock().unwrap();
            u.env = env.iter().map(|s| s.to_string()).collect();
            u.does = does.iter().map(|(n, d)| (n.to_string(), *d)).collect();
        }
        let manager = connect(&run);
        manager
            .object_server()
            .at("/org/freedesktop/systemd1", Manager(units.clone()))
            .unwrap();
        manager.request_name("org.freedesktop.systemd1").unwrap();
        let app = connect(&run);
        Some(Guest {
            dir,
            bus,
            units,
            manager: Some(manager),
            app,
        })
    }

    /// Asks the bus to start the backend, as the portal frontend does.
    fn ask(&self) -> (zbus::Result<()>, Duration) {
        self.ask_for(GTK)
    }

    fn ask_for(&self, name: &str) -> (zbus::Result<()>, Duration) {
        let t = Instant::now();
        let r = self
            .app
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "StartServiceByName",
                &(name, 0u32),
            )
            .map(|_| ());
        (r, t.elapsed())
    }

    fn started(&self) -> Vec<String> {
        self.units.lock().unwrap().started.clone()
    }
}

/// Well under the 25 s a caller would wait.
const AT_ONCE: Duration = Duration::from_secs(10);

#[test]
fn a_backend_that_cannot_start_is_an_error_at_once() {
    for (env, unit, does) in [
        (vec!["WAYLAND_DISPLAY=wayland-1"], UNIT, Does::Skip),
        (vec!["WAYLAND_DISPLAY=wayland-1"], UNIT, Does::Fail),
        (vec![], OUTSIDE, Does::Fail),
    ] {
        let Some(guest) = Guest::new(&env, &[(unit, does)]) else {
            return;
        };
        let (r, took) = guest.ask();
        assert!(r.is_err(), "{unit} did not start");
        assert!(took < AT_ONCE, "the caller waited {took:?}");
        assert_eq!(guest.started(), [unit]);
    }
}

#[test]
fn a_backend_with_no_display_is_not_tried_a_dozen_times() {
    let Some(guest) = Guest::new(&[], &[(OUTSIDE, Does::Fail)]) else {
        return;
    };
    assert!(guest.ask().0.is_err());
    assert!(guest.ask().0.is_err());
    assert_eq!(guest.started(), [OUTSIDE]);
    // One that failed a while ago is tried again.
    guest
        .units
        .lock()
        .unwrap()
        .state
        .get_mut(OUTSIDE)
        .unwrap()
        .1 -= 3_000_000;
    guest
        .units
        .lock()
        .unwrap()
        .does
        .insert(OUTSIDE.into(), Does::Run);
    let (r, _) = guest.ask();
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(guest.started(), [OUTSIDE, OUTSIDE]);
}

#[test]
fn a_session_gets_the_images_own_unit() {
    let Some(guest) = Guest::new(&[], &[(OUTSIDE, Does::Run), (UNIT, Does::Run)]) else {
        return;
    };
    assert!(guest.ask().0.is_ok());
    // A session starts: what ran outside one makes way.
    guest.units.lock().unwrap().env = vec!["DISPLAY=:0".into()];
    droidc::portal_start::end_outside_session(&guest.app, &guest.run());
    assert!(guest
        .units
        .lock()
        .unwrap()
        .stopped
        .contains(&OUTSIDE.to_string()));
    assert!(guest.ask().0.is_ok());
    assert_eq!(guest.started(), [OUTSIDE, UNIT]);
}

#[test]
fn an_app_on_its_own_gets_a_portal_that_needs_no_session() {
    // The image's own unit is refused without a session (#399).
    let does = [(PORTAL_OUTSIDE, Does::Run), (PORTAL_UNIT, Does::Fail)];
    let Some(guest) = Guest::new(&[], &does) else {
        return;
    };
    let _display = std::os::unix::net::UnixListener::bind(guest.run().join("wayland-0")).unwrap();
    let (r, _) = guest.ask_for(PORTAL);
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(guest.started(), [PORTAL_OUTSIDE]);
    // It had a display from the start.
    assert!(!droidc::portal_start::display_is_up(&guest.run(), || Ok(
        guest.app.clone()
    )));

    // A session starts: the image's own, which can run now.
    {
        let mut u = guest.units.lock().unwrap();
        u.env = vec!["WAYLAND_DISPLAY=wayland-1".into()];
        u.does.insert(PORTAL_UNIT.into(), Does::Run);
    }
    droidc::portal_start::end_outside_session(&guest.app, &guest.run());
    let mut stopped = guest.units.lock().unwrap().stopped.clone();
    stopped.sort();
    assert_eq!(stopped, [OUTSIDE, PORTAL_OUTSIDE]);
    assert!(guest.ask_for(PORTAL).0.is_ok());
    assert_eq!(guest.started(), [PORTAL_OUTSIDE, PORTAL_UNIT]);
}

#[test]
fn a_portal_from_before_the_display_starts_again_once() {
    let does = [(PORTAL_OUTSIDE, Does::Run), (OUTSIDE, Does::Fail)];
    let Some(guest) = Guest::new(&[], &does) else {
        return;
    };
    let restarted = || guest.units.lock().unwrap().restarted.clone();
    let up = || droidc::portal_start::display_is_up(&guest.run(), || Ok(guest.app.clone()));
    assert!(guest.ask_for(PORTAL).0.is_ok());
    assert!(guest.ask().0.is_err(), "the backend needs a display");
    assert!(!up(), "there is no display yet");
    assert!(restarted().is_empty());
    let display = std::os::unix::net::UnixListener::bind(guest.run().join("wayland-0")).unwrap();
    // The backend's unit is still ending, and fails while the portal is about to start again.
    let set = |units: &Shared, state| {
        units
            .lock()
            .unwrap()
            .state
            .insert(OUTSIDE.into(), (state, monotonic_us()));
    };
    set(&guest.units, "deactivating");
    let units = guest.units.clone();
    let ending = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        set(&units, "failed");
    });
    // A second app that comes meanwhile waits for the portal too.
    std::thread::scope(|s| {
        let first = s.spawn(up);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!up());
        assert_eq!(restarted(), [PORTAL_OUTSIDE]);
        assert!(first.join().unwrap());
    });
    ending.join().unwrap();
    assert!(!up(), "an app's dialogs outlive the next app's start");
    assert_eq!(restarted(), [PORTAL_OUTSIDE]);
    // The backend is tried again at once, though it failed a moment ago.
    guest
        .units
        .lock()
        .unwrap()
        .does
        .insert(OUTSIDE.into(), Does::Run);
    assert!(guest.ask().0.is_ok());
    drop(display);

    // A session's portal is not this one's concern.
    std::fs::remove_file(guest.run().join("wayland-0")).unwrap();
    droidc::portal_start::end_outside_session(&guest.app, &guest.run());
    assert!(guest.ask_for(PORTAL).0.is_ok());
    droidc::portal_start::end_outside_session(&guest.app, &guest.run());
    let _display = std::os::unix::net::UnixListener::bind(guest.run().join("wayland-0")).unwrap();
    assert!(!up());
}

#[test]
fn no_user_manager_is_an_error_at_once() {
    let Some(mut guest) = Guest::new(&[], &[]) else {
        return;
    };
    drop(guest.manager.take());
    let (r, took) = guest.ask();
    assert!(r.is_err());
    assert!(took < AT_ONCE, "the caller waited {took:?}");
}
