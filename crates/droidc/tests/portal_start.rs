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
            c.request_name(GTK).await.unwrap();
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
        let _ = c.release_name(GTK).await;
        let mut u = self.0.lock().unwrap();
        u.state.insert(name.clone(), ("inactive", monotonic_us()));
        u.stopped.push(name);
        ObjectPath::try_from("/org/freedesktop/systemd1/job/2")
            .unwrap()
            .into()
    }

    async fn load_unit(
        &self,
        name: String,
        #[zbus(object_server)] server: &zbus::ObjectServer,
    ) -> OwnedObjectPath {
        let which = if name == OUTSIDE { "outside" } else { "unit" };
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

    /// An image with the GTK backend, on a bus that asks droidc for it.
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
        std::fs::write(
            data.join(format!("dbus-1/services/{GTK}.service")),
            format!("[D-BUS Service]\nName={GTK}\nExec=/bin/false\nSystemdService={UNIT}\n"),
        )
        .unwrap();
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
        let t = Instant::now();
        let r = self
            .app
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "StartServiceByName",
                &(GTK, 0u32),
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
    assert_eq!(guest.units.lock().unwrap().stopped, [OUTSIDE]);
    assert!(guest.ask().0.is_ok());
    assert_eq!(guest.started(), [OUTSIDE, UNIT]);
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
