//! The portal frontend before and after host-link (#305), with the real `xdg-desktop-portal` on the
//! keeper's session bus. Where droidc's document store stands in (no FUSE), the document portal can't
//! start and the frontend exits with status 1 without it. So the keeper answers for the document
//! portal from the start, and an app's first portal call during init gets an answer before host-link
//! comes up; host-link then takes the document portal over at the same mount point.
//!
//! Needs `dbus-daemon` and `/usr/libexec/xdg-desktop-portal`; skipped without them. The bus here starts
//! services itself rather than through `systemd --user`, so a frontend that can't start is an error
//! rather than the 25 s wait #305 saw: the test shows the frontend starts before host-link, not the
//! user manager's activation.

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

const FRONTEND: &str = "/usr/libexec/xdg-desktop-portal";
const DOCUMENTS: &str = "org.freedesktop.portal.Documents";
const DESKTOP: &str = "org.freedesktop.portal.Desktop";
/// How long host-link may take to say it is ready, or to quit once its stdin closes.
const LINK_DEADLINE: Duration = Duration::from_secs(60);

fn have(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

/// A container with no FUSE: the image's document portal fails as it starts (what its masked unit
/// does under the user manager), and the frontend and nothing else from the image is activatable.
struct Guest {
    _dir: tempfile::TempDir,
    root: PathBuf,
    run: PathBuf,
    keeper: Option<Child>,
    link: Option<Child>,
}

impl Guest {
    fn new() -> Guest {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let services = root.join("data/dbus-1/services");
        std::fs::create_dir_all(&services).unwrap();
        // The bus reads these first, so they win over the image's files of the same names.
        for (name, exec) in [
            (DOCUMENTS, "/bin/false"),
            ("org.freedesktop.portal.Desktop", FRONTEND),
            ("org.freedesktop.impl.portal.desktop.gtk", "/bin/false"),
            ("org.freedesktop.impl.portal.desktop.gnome", "/bin/false"),
        ] {
            std::fs::write(
                services.join(format!("{name}.service")),
                format!("[D-BUS Service]\nName={name}\nExec={exec}\n"),
            )
            .unwrap();
        }
        let run = root.join("run");
        std::fs::create_dir_all(&run).unwrap();
        Guest {
            _dir: dir,
            root,
            run,
            keeper: None,
            link: None,
        }
    }

    fn log(&self, name: &str) -> PathBuf {
        self.root.join(format!("{name}.log"))
    }

    /// The end of the keeper's and host-link's stderr, for a failure message.
    fn tail(&self) -> String {
        let mut out = String::new();
        for name in ["keeper", "host-link"] {
            let text = std::fs::read_to_string(self.log(name)).unwrap_or_default();
            let lines: Vec<&str> = text.lines().collect();
            out += &format!("--- {name} stderr (end) ---\n");
            for l in &lines[lines.len().saturating_sub(40)..] {
                out += l;
                out.push('\n');
            }
        }
        out
    }

    fn droidc(&self, documents: &str) -> Command {
        // host-link runs `systemctl --user`: never against the developer's own session (#318).
        droidc::test_support::assert_private_runtime(&self.run);
        let mut c = Command::new(env!("CARGO_BIN_EXE_droidc"));
        c.env("XDG_RUNTIME_DIR", &self.run)
            .env("HOME", &self.root)
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_CURRENT_DESKTOP", "GNOME")
            .env("DROIDC_FILES_DIR", self.root.join("droidc-files"))
            .env("DROIDC_DOCUMENTS", documents)
            .env("FLATPAK_SYSTEM_DIR", self.root.join("flatpak"))
            .env("FLATPAK_USER_DIR", self.root.join("flatpak-user"))
            .env("DROIDC_HOST_LINK_SOCKET", self.root.join("link.sock"))
            .env("DROIDC_GSETTINGS", "/bin/true")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
            .env_remove("DROIDC_USER_SERVICES")
            .env_remove("DROIDC_ROOT")
            .env_remove("DROIDC_CONTAINER")
            .env_remove("DROIDC_GUEST_ROOTFS");
        c
    }

    /// The keeper, once it says it is ready (what a supervisor waits for before it starts a session).
    fn start_keeper(&mut self, documents: &str) -> zbus::blocking::Connection {
        let keeper = self
            .droidc(documents)
            .args(["user-services", "--stay"])
            // Its own group, so the bus and what it started stop with it.
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(self.log("keeper")).unwrap())
            .spawn()
            .unwrap();
        self.keeper = Some(keeper);
        let state = self.run.join("droidc/state.json");
        let deadline = Instant::now() + Duration::from_secs(15);
        while !state.exists() {
            assert!(
                Instant::now() < deadline,
                "the keeper never got ready\n{}",
                self.tail()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        zbus::blocking::connection::Builder::address(
            format!("unix:path={}", self.run.join("bus").display()).as_str(),
        )
        .unwrap()
        .method_timeout(Duration::from_secs(20))
        .build()
        .unwrap()
    }
}

impl Guest {
    /// host-link on the keeper's bus, in its own process group. Returns its stdout's lines, read on a
    /// thread so a host-link that stalls can't hang the test.
    fn start_link(&mut self) -> Receiver<String> {
        let mut link = self
            .droidc("on")
            .arg("host-link")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}", self.run.join("bus").display()),
            )
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(self.log("host-link")).unwrap())
            .spawn()
            .unwrap();
        let out = BufReader::new(link.stdout.take().unwrap());
        self.link = Some(link);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        rx
    }

    /// Waits for host-link's `ready` line, within [`LINK_DEADLINE`].
    fn wait_ready(&self, lines: &Receiver<String>) {
        let deadline = Instant::now() + LINK_DEADLINE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match lines.recv_timeout(left) {
                Ok(line) if line.contains("\"ready\"") => return,
                Ok(_) => {}
                Err(e) => panic!("host-link never got ready ({e})\n{}", self.tail()),
            }
        }
    }

    /// Closes host-link's stdin, which stops it, and waits for it within [`LINK_DEADLINE`].
    fn stop_link(&mut self) -> ExitStatus {
        let link = self.link.as_mut().expect("no host-link");
        drop(link.stdin.take());
        let deadline = Instant::now() + LINK_DEADLINE;
        loop {
            if let Some(status) = self.link.as_mut().unwrap().try_wait().unwrap() {
                self.link = None;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "host-link did not quit\n{}",
                self.tail()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Kills `child`'s process group (it leads one) and reaps it.
fn kill_group(mut child: Child) {
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", child.id())])
        .status();
    let _ = child.wait();
}

impl Drop for Guest {
    fn drop(&mut self) {
        // Also on a failed assertion, so nothing outlives the test.
        if let Some(link) = self.link.take() {
            kill_group(link);
        }
        if let Some(k) = self.keeper.take() {
            // The keeper's group: it, the bus, and the frontend, which also quits with its bus.
            kill_group(k);
        }
    }
}

fn owner(conn: &zbus::blocking::Connection, name: &str) -> Option<String> {
    zbus::blocking::fdo::DBusProxy::new(conn)
        .unwrap()
        .get_name_owner(name.try_into().unwrap())
        .ok()
        .map(|o| o.to_string())
}

/// The portals the frontend serves, from an app's first call to it: starting it if needed, as a GTK
/// app's first portal call during init does. A frontend that failed as it started serves none.
fn portals(conn: &zbus::blocking::Connection) -> (zbus::Result<Vec<String>>, Duration) {
    let t = Instant::now();
    let r = conn
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.DBus.Introspectable"),
            "Introspect",
            &(),
        )
        .and_then(|m| m.body().deserialize::<String>())
        .map(|xml| {
            xml.split("<interface name=\"")
                .skip(1)
                .filter_map(|s| s.split('"').next())
                .filter(|i| i.starts_with("org.freedesktop.portal."))
                .map(str::to_string)
                .collect()
        });
    (r, t.elapsed())
}

/// A portal's `version`, answered by the frontend itself.
fn version(conn: &zbus::blocking::Connection, portal: &str) -> u32 {
    let reply = conn
        .call_method(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &(portal, "version"),
        )
        .unwrap();
    let v: zbus::zvariant::OwnedValue = reply.body().deserialize().unwrap();
    u32::try_from(v).unwrap()
}

fn mount_point(conn: &zbus::blocking::Connection) -> PathBuf {
    let reply = conn
        .call_method(
            Some(DOCUMENTS),
            "/org/freedesktop/portal/documents",
            Some(DOCUMENTS),
            "GetMountPoint",
            &(),
        )
        .unwrap();
    let raw: Vec<u8> = reply.body().deserialize().unwrap();
    PathBuf::from(String::from_utf8(raw).unwrap().trim_end_matches('\0'))
}

fn skipped() -> bool {
    if !have("dbus-daemon") || !Path::new(FRONTEND).is_file() {
        eprintln!("skipped: needs dbus-daemon and {FRONTEND}");
        return true;
    }
    false
}

/// Without an early document portal, the frontend can't start before host-link: the cause of #305.
#[test]
fn without_a_document_portal_the_frontend_does_not_start() {
    if skipped() {
        return;
    }
    let mut guest = Guest::new();
    let conn = guest.start_keeper("off");
    // It takes its name and answers, but starts none of its portals, then exits with status 1.
    let (r, _) = portals(&conn);
    let served = r.unwrap_or_else(|e| panic!("the frontend did not answer: {e}\n{}", guest.tail()));
    assert!(
        served.is_empty(),
        "the frontend served {served:?} with no document portal"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while owner(&conn, DESKTOP).is_some() {
        assert!(
            Instant::now() < deadline,
            "the frontend kept running\n{}",
            guest.tail()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // For that reason (its stderr goes to the bus's, which is the keeper's), not another.
    let log = std::fs::read_to_string(guest.log("keeper")).unwrap();
    assert!(
        log.contains("Starting portals failed: No document portal"),
        "the frontend went for another reason\n{}",
        guest.tail()
    );
}

#[test]
fn the_frontend_answers_before_host_link_and_host_link_takes_the_documents_over() {
    if skipped() {
        return;
    }
    let mut guest = Guest::new();
    let conn = guest.start_keeper("on");

    // Before any host-link: the keeper answers for the document portal.
    let early = owner(&conn, DOCUMENTS).expect("nobody answers for the document portal");
    assert_eq!(mount_point(&conn), guest.run.join("doc"));

    // An app's first portal call starts the frontend, which serves its portals. (Settings, what GTK
    // asks for first, comes from a desktop's backend, which this bus has none of.)
    let (r, took) = portals(&conn);
    let served = r.expect("the frontend did not start");
    let frontend = owner(&conn, DESKTOP).expect("no frontend");
    assert!(!served.is_empty(), "the frontend serves no portals");
    assert!(took < Duration::from_secs(10), "the call took {took:?}");
    assert!(version(&conn, &served[0]) > 0);

    // host-link comes up late and takes the document portal over, at the same mount point.
    let lines = guest.start_link();
    guest.wait_ready(&lines);
    let now = owner(&conn, DOCUMENTS).expect("nobody answers for the document portal");
    assert_ne!(
        now, early,
        "host-link did not take the document portal over"
    );
    assert_eq!(mount_point(&conn), guest.run.join("doc"));
    // The same frontend, still serving what it did (it may add portals it exports later, such as
    // Secret).
    assert_eq!(
        owner(&conn, DESKTOP).as_deref(),
        Some(frontend.as_str()),
        "the frontend went\n{}",
        guest.tail()
    );
    let now = portals(&conn).0.unwrap();
    assert!(
        served.iter().all(|p| now.contains(p)),
        "the frontend serves {now:?}, not {served:?}"
    );

    // When host-link goes, the keeper answers again.
    let status = guest.stop_link();
    assert!(status.success(), "host-link: {status}\n{}", guest.tail());
    let deadline = Instant::now() + Duration::from_secs(5);
    while owner(&conn, DOCUMENTS).as_deref() != Some(early.as_str()) {
        assert!(Instant::now() < deadline, "the keeper did not answer again");
        std::thread::sleep(Duration::from_millis(50));
    }
}
