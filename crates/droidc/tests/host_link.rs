//! `droidc host-link` as the host runs it: a `ready` line on stdout, then an `appearance` line on
//! stdin becomes GSettings writes (through a fake `gsettings`), and closing stdin ends it cleanly. With
//! a private session bus, `droidc open` reaches the host as an `open-uri` line.

#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

#[test]
fn appearance_from_the_host_reaches_gsettings() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls");
    let fake = dir.path().join("gsettings");
    std::fs::write(
        &fake,
        format!("#!/bin/sh\necho \"$*\" >> {}\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut child = droidc_in(dir.path())
        .arg("host-link")
        .env("DROIDC_GSETTINGS", &fake)
        .env("HOME", dir.path())
        .env_remove("XDG_DATA_HOME")
        .env_remove("XDG_CONFIG_HOME")
        // No session bus here: links are skipped with a warning.
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}/no-bus", dir.path().display()),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    out.read_line(&mut first).unwrap();
    let ready: serde_json::Value = serde_json::from_str(&first).unwrap();
    assert_eq!(ready["kind"], "ready", "{first}");
    assert_eq!(ready["version"], droidc::VERSION, "{first}");
    assert_eq!(ready["protocol"], 1, "{first}");
    assert_eq!(
        ready["capabilities"],
        serde_json::json!(droidc::notifications::CAPABILITIES),
        "{first}"
    );

    {
        let mut stdin = child.stdin.take().unwrap();
        // Something a newer host might send, then the real thing twice (the second changes nothing).
        writeln!(stdin, r#"{{"kind":"from-the-future","x":1}}"#).unwrap();
        let a = r##"{"kind":"appearance","dark":true,"accent":"#6750A4","text_scale":1.3}"##;
        writeln!(stdin, "{a}").unwrap();
        writeln!(stdin, "{a}").unwrap();
        writeln!(stdin, r#"{{"kind":"appearance","dark":false}}"#).unwrap();
        writeln!(stdin, r#"{{"kind":"screen-lock","by_android":true}}"#).unwrap();
    }
    let status = child.wait().unwrap();
    let mut err = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut err).unwrap();
    assert!(status.success(), "{err}");
    assert!(err.contains("skipped a line"), "{err}");

    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        vec![
            "set org.gnome.desktop.interface color-scheme 'prefer-dark'",
            "set org.gnome.desktop.interface accent-color 'purple'",
            "set org.gnome.desktop.interface text-scaling-factor 1.30",
            "set org.gnome.desktop.interface color-scheme 'default'",
            "set org.gnome.desktop.screensaver lock-enabled false",
            "set org.gnome.desktop.session idle-delay uint32 0",
            "set org.gnome.settings-daemon.plugins.power sleep-inactive-ac-type 'nothing'",
            "set org.gnome.settings-daemon.plugins.power sleep-inactive-battery-type 'nothing'",
        ]
    );
}

use droidc::test_support::BusGuard as Bus;

/// `droidc` with a session of its own: `host-link` restarts `xdg-desktop-portal.service` through
/// `systemctl --user`, which must never reach the developer's real user manager (#318). Tests that run
/// a bus set `DBUS_SESSION_BUS_ADDRESS` after this, which wins.
fn droidc_in(dir: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_droidc"));
    droidc::test_support::private_session(
        &mut c,
        &dir.join("private-run"),
        &format!("unix:path={}/no-bus", dir.display()),
    );
    c
}

#[test]
fn links_opened_in_the_guest_reach_the_host() {
    let Some(bus) = Bus::session() else {
        eprintln!("skipped: no dbus-daemon");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    // The user's own browser choice for https stays.
    std::fs::write(
        config.join("mimeapps.list"),
        "[Default Applications]\nx-scheme-handler/https=org.mozilla.firefox.desktop\n",
    )
    .unwrap();
    let env = |c: &mut Command| {
        // One private bus stands in for both the session bus and the system bus.
        c.env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
            .env("DBUS_SYSTEM_BUS_ADDRESS", &bus.address)
            .env("HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path().join("data"))
            .env("XDG_CONFIG_HOME", &config)
            .env("DROIDC_GSETTINGS", "/bin/true");
    };

    let mut cmd = droidc_in(dir.path());
    env(&mut cmd);
    let mut link = cmd
        .arg("host-link")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(link.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert!(line.contains(r#""kind":"ready""#), "{line}");

    // The guest's saved passwords are asked for on their own schedule; everything else is in order.
    let mut next = |line: &mut String| loop {
        line.clear();
        assert_ne!(out.read_line(line).unwrap(), 0, "host-link ended");
        if !line.contains(r#""kind":"secrets-open""#) {
            break;
        }
    };

    let open = |uri: &str| {
        let mut c = droidc_in(dir.path());
        env(&mut c);
        c.args(["open", uri]).output().unwrap()
    };
    let ok = open("https://example.org/a?b=1");
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    next(&mut line);
    let msg: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(msg["kind"], "open-uri");
    assert_eq!(msg["uri"], "https://example.org/a?b=1");

    // Not for Android: refused before the bus, and nothing reaches the host.
    let no = open("file:///etc/passwd");
    assert!(!no.status.success());
    let mail = open("mailto:someone@example.org");
    assert!(mail.status.success());
    next(&mut line);
    assert!(line.contains("mailto:someone@example.org"), "{line}");

    // Battery: the host's line reaches GNOME as UPower's display device.
    {
        let stdin = link.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"kind":"battery","present":true,"percent":61,"status":"discharging","plugged":false}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let mut percent = String::new();
    for _ in 0..50 {
        let o = Command::new("dbus-send")
            .args([
                &format!("--bus={}", bus.address),
                "--print-reply=literal",
                "--dest=org.freedesktop.UPower",
                "/org/freedesktop/UPower/devices/DisplayDevice",
                "org.freedesktop.DBus.Properties.Get",
                "string:org.freedesktop.UPower.Device",
                "string:Percentage",
            ])
            .output();
        let Ok(o) = o else {
            eprintln!("skipped the battery check: no dbus-send");
            percent = "61".into();
            break;
        };
        percent = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if percent.ends_with("61") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(percent.ends_with("61"), "Percentage: {percent:?}");

    // Network: a metered connection reaches GLib's network monitor as NetworkManager's `Metered`.
    {
        let stdin = link.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"kind":"network","connected":true,"validated":true,"metered":true,"transport":"cellular"}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let mut metered = String::new();
    for _ in 0..50 {
        let Ok(o) = Command::new("dbus-send")
            .args([
                &format!("--bus={}", bus.address),
                "--print-reply=literal",
                "--dest=org.freedesktop.NetworkManager",
                "/org/freedesktop/NetworkManager",
                "org.freedesktop.DBus.Properties.Get",
                "string:org.freedesktop.NetworkManager",
                "string:Metered",
            ])
            .output()
        else {
            metered = "uint32 1".into();
            break;
        };
        metered = String::from_utf8_lossy(&o.stdout).trim().to_string();
        if metered.ends_with("uint32 1") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(metered.ends_with("uint32 1"), "Metered: {metered:?}");

    drop(link.stdin.take());
    assert!(link.wait().unwrap().success());

    // The handler is installed, and the default only where there was none.
    let entry = dir
        .path()
        .join("data/applications/dev.droidc.AndroidOpen.desktop");
    assert!(std::fs::read_to_string(entry).unwrap().contains(" open %u"));
    let mimeapps = std::fs::read_to_string(config.join("mimeapps.list")).unwrap();
    assert!(
        mimeapps.contains("x-scheme-handler/https=org.mozilla.firefox.desktop"),
        "{mimeapps}"
    );
    assert!(
        mimeapps.contains("x-scheme-handler/http=dev.droidc.AndroidOpen.desktop;"),
        "{mimeapps}"
    );
    assert!(
        !mimeapps.contains("x-scheme-handler/https=dev.droidc"),
        "{mimeapps}"
    );
}

/// Reads host-link's next line to the host.
fn next_json(out: &mut impl BufRead) -> serde_json::Value {
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
}

/// The next line of `kind`, skipping others (keep-awake, notifications).
fn next_of(out: &mut impl BufRead, kind: &str) -> serde_json::Value {
    loop {
        let v = next_json(out);
        if v["kind"] == kind {
            return v;
        }
    }
}

#[test]
fn accessibility_address_is_requested_for_a_live_desktop() {
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};
    use zbus::blocking::connection::Builder;

    struct AccessibilityBus(Arc<Mutex<Option<String>>>);

    #[zbus::interface(name = "org.a11y.Bus")]
    impl AccessibilityBus {
        fn get_address(&self) -> zbus::fdo::Result<String> {
            self.0
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| zbus::fdo::Error::ServiceUnknown("AT-SPI is unavailable".to_owned()))
        }
    }

    struct AccessibilityStatus(Arc<AtomicBool>, Arc<AtomicBool>);

    #[zbus::interface(name = "org.a11y.Status")]
    impl AccessibilityStatus {
        #[zbus(property)]
        fn is_enabled(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }

        #[zbus(property)]
        fn set_is_enabled(&self, enabled: bool) {
            self.0.store(enabled, Ordering::Relaxed);
        }

        #[zbus(property)]
        fn screen_reader_enabled(&self) -> bool {
            self.1.load(Ordering::Relaxed)
        }

        #[zbus(property)]
        fn set_screen_reader_enabled(&self, enabled: bool) {
            self.1.store(enabled, Ordering::Relaxed);
        }
    }

    struct Registry;

    #[zbus::interface(name = "org.a11y.atspi.Registry")]
    impl Registry {
        fn get_registered_events(&self) {}
    }

    let dir = tempfile::tempdir().unwrap();
    let Some(session) = Bus::session_at(&dir.path().join("bus")) else {
        eprintln!("skipped: no dbus-daemon");
        return;
    };
    let atspi_dir = dir.path().join("at-spi");
    std::fs::create_dir(&atspi_dir).unwrap();
    let atspi = Bus::session_at(&atspi_dir.join("bus")).unwrap();
    let _registry = Builder::address(atspi.address.as_str())
        .unwrap()
        .name("org.a11y.atspi.Registry")
        .unwrap()
        .serve_at("/org/a11y/atspi/registry", Registry)
        .unwrap()
        .build()
        .unwrap();
    // Both flags start on, as an earlier droidc or a finished TalkBack session left them.
    let enabled = Arc::new(AtomicBool::new(true));
    let reader = Arc::new(AtomicBool::new(true));
    let flags = || {
        (
            enabled.load(Ordering::Relaxed),
            reader.load(Ordering::Relaxed),
        )
    };
    let address = Arc::new(Mutex::new(Some(atspi.address.clone())));
    let _launcher = Builder::address(session.address.as_str())
        .unwrap()
        .name("org.a11y.Bus")
        .unwrap()
        .serve_at("/org/a11y/bus", AccessibilityBus(address.clone()))
        .unwrap()
        .serve_at(
            "/org/a11y/bus",
            AccessibilityStatus(enabled.clone(), reader.clone()),
        )
        .unwrap()
        .build()
        .unwrap();
    let mut link = droidc_in(dir.path())
        .arg("host-link")
        .env("DBUS_SESSION_BUS_ADDRESS", &session.address)
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            format!("unix:path={}/no-bus", dir.path().display()),
        )
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("DROIDC_HOST_LINK_SOCKET", dir.path().join("link.sock"))
        .env("DROIDC_FILES_DIR", dir.path().join("files"))
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(link.stdout.take().unwrap());
    assert_eq!(next_json(&mut out)["kind"], "ready");
    let mut to_link = link.stdin.take().unwrap();
    macro_rules! query {
        () => {{
            writeln!(to_link, r#"{{"kind":"accessibility-bus"}}"#).unwrap();
            next_of(&mut out, "accessibility-bus")
        }};
    }

    assert!(query!()["address"].is_null());
    assert_eq!(flags(), (true, true), "no desktop, so nothing is written");

    let wayland = UnixListener::bind(dir.path().join("wayland-1")).unwrap();
    droidc::session_env::write(
        dir.path(),
        123,
        &[("WAYLAND_DISPLAY", "wayland-1".to_owned())],
    )
    .unwrap();
    // Finding the bus must not turn the screen reader flags on; with the host saying nothing they
    // are cleared, so apps don't think an assistive technology runs.
    assert_eq!(query!()["address"], atspi.address);
    assert_eq!(flags(), (false, false));

    // TalkBack starts: both flags go on, with no reply line for a state change.
    let wait_for = |want: (bool, bool)| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while flags() != want && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(flags(), want);
    };
    writeln!(to_link, r#"{{"kind":"screen-reader","enabled":true}}"#).unwrap();
    wait_for((true, true));
    // A desktop restart resets the flags; the next address request writes the host's state again.
    enabled.store(false, Ordering::Relaxed);
    reader.store(false, Ordering::Relaxed);
    assert_eq!(query!()["address"], atspi.address);
    assert_eq!(flags(), (true, true));
    // TalkBack stops: both go off again.
    writeln!(to_link, r#"{{"kind":"screen-reader","enabled":false}}"#).unwrap();
    wait_for((false, false));
    assert_eq!(query!()["address"], atspi.address);
    assert_eq!(flags(), (false, false));

    *address.lock().unwrap() = None;
    assert!(query!()["address"].is_null());
    *address.lock().unwrap() = Some(atspi.address.clone());

    // The host link survives the desktop stopping and must stop advertising its address.
    drop(wayland);
    assert!(query!()["address"].is_null());

    // A new desktop answers, but its accessibility socket leaves D-Bus authentication hanging.
    std::fs::remove_file(dir.path().join("wayland-1")).unwrap();
    let _wayland = UnixListener::bind(dir.path().join("wayland-1")).unwrap();
    let silent_path = atspi_dir.join("silent");
    let silent = UnixListener::bind(&silent_path).unwrap();
    silent.set_nonblocking(true).unwrap();
    *address.lock().unwrap() = Some(format!("unix:path={}", silent_path.display()));

    let result = (|| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        writeln!(to_link, r#"{{"kind":"accessibility-bus"}}"#)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let _silent_peer = loop {
            match silent.accept() {
                Ok((peer, _)) => break peer,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(format!("waiting for the AT-SPI client: {e}").into()),
            }
        };

        // The stdin dispatcher must still pass a reply back to a command in the guest.
        let mut command = UnixStream::connect(dir.path().join("link.sock"))?;
        command.set_read_timeout(Some(Duration::from_secs(2)))?;
        writeln!(command, r#"{{"kind":"adb-port"}}"#)?;
        let (messages, received) = mpsc::channel();
        std::thread::spawn(move || {
            for line in out.lines().map_while(Result::ok) {
                if messages.send(line).is_err() {
                    break;
                }
            }
        });
        let receive = |kind, timeout| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
            let deadline = Instant::now() + timeout;
            loop {
                let line =
                    received.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
                let message: serde_json::Value = serde_json::from_str(&line)?;
                if message["kind"] == kind {
                    return Ok(message);
                }
            }
        };
        let request = receive("adb-port", Duration::from_secs(2))?;
        let id = request["id"]
            .as_u64()
            .ok_or("ADB request is missing its ID")?;
        writeln!(to_link, r#"{{"kind":"reply","id":{id},"ok":true}}"#)?;
        let mut reply = String::new();
        BufReader::new(command).read_line(&mut reply)?;
        if serde_json::from_str::<serde_json::Value>(&reply)?["ok"] != true {
            return Err(format!("host-link did not route the ADB reply: {reply}").into());
        }

        receive("accessibility-bus", Duration::from_secs(5))
    })();
    drop(to_link);
    if result.is_err() {
        let _ = link.kill();
    }
    let status = link.wait().unwrap();
    let response = result.unwrap();
    assert_eq!(
        response,
        serde_json::json!({"kind": "accessibility-bus", "address": null})
    );
    assert!(status.success());
}

#[test]
fn droidc_adb_pair_gets_the_code_from_the_host_and_pairs() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("link.sock");
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let log = dir.path().join("adb-calls");
    // A fake adb: logs its args, stdin and server socket, and answers like the real one.
    std::fs::write(
        bin.join("adb"),
        format!(
            "#!/bin/sh\nin=$(cat)\necho \"$* | $in | $ADB_SERVER_SOCKET\" >> {}\n\
             case \"$1\" in pair) echo \"Enter pairing code: Successfully paired to $2 [guid=x]\";;\n\
             connect) echo \"connected to $2\";; esac\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(bin.join("adb"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut link = droidc_in(dir.path())
        .arg("host-link")
        .env("DROIDC_HOST_LINK_SOCKET", &socket)
        .env("DROIDC_GSETTINGS", "/bin/true")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(link.stdout.take().unwrap());
    let mut to_link = link.stdin.take().unwrap();
    assert_eq!(next_json(&mut out)["kind"], "ready");

    // Anything but the guest commands' own kinds is refused at the socket.
    {
        let mut s = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        writeln!(s, r#"{{"kind":"appearance","dark":true}}"#).unwrap();
        let mut reply = String::new();
        BufReader::new(&s).read_line(&mut reply).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["ok"], false, "{reply}");
    }

    let pair = droidc_in(dir.path())
        .args(["adb", "pair"])
        .env("DROIDC_HOST_LINK_SOCKET", &socket)
        .env("HOME", dir.path())
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env_remove("ADB_SERVER_SOCKET")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // It tries to connect first; nothing is paired yet, so Wireless debugging's port is no use.
    let req = next_of(&mut out, "adb-port");
    let id = req["id"].as_u64().unwrap();
    writeln!(
        to_link,
        r#"{{"kind":"reply","id":{id},"ok":false,"error":"Wireless debugging is off"}}"#
    )
    .unwrap();

    let req = next_of(&mut out, "adb-pair");
    let id = req["id"].as_u64().unwrap();
    writeln!(
        to_link,
        r#"{{"kind":"progress","id":{id},"message":"Type the code in Selkie's notification."}}"#
    )
    .unwrap();
    writeln!(
        to_link,
        r#"{{"kind":"reply","id":{id},"ok":true,"port":37215,"code":"123 456"}}"#
    )
    .unwrap();

    let req = next_of(&mut out, "adb-port");
    let id = req["id"].as_u64().unwrap();
    writeln!(
        to_link,
        r#"{{"kind":"reply","id":{id},"ok":true,"port":41000}}"#
    )
    .unwrap();

    let done = pair.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&done.stdout);
    let stderr = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{stdout}{stderr}");
    assert!(
        stderr.contains("Type the code in Selkie's notification."),
        "{stderr}"
    );
    assert!(
        stdout.contains("Connected to this device at 127.0.0.1:41000"),
        "{stdout}"
    );
    let calls = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        vec![
            "pair 127.0.0.1:37215 | 123456 | localfilesystem:/run/droidc-adb.sock",
            "connect 127.0.0.1:41000 |  | localfilesystem:/run/droidc-adb.sock",
        ]
    );

    drop(to_link);
    assert!(link.wait().unwrap().success());
    assert!(!socket.exists(), "the link removes its socket when it ends");
}

#[test]
fn droidc_adb_pair_asks_for_no_code_where_a_pairing_still_connects() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("link.sock");
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let log = dir.path().join("adb-calls");
    std::fs::write(
        bin.join("adb"),
        format!(
            "#!/bin/sh\necho \"$*\" >> {}\ncase \"$1\" in connect) echo \"connected to $2\";; esac\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(bin.join("adb"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut link = droidc_in(dir.path())
        .arg("host-link")
        .env("DROIDC_HOST_LINK_SOCKET", &socket)
        .env("DROIDC_GSETTINGS", "/bin/true")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(link.stdout.take().unwrap());
    let mut to_link = link.stdin.take().unwrap();
    assert_eq!(next_json(&mut out)["kind"], "ready");

    let pair = droidc_in(dir.path())
        .args(["adb", "pair"])
        .env("DROIDC_HOST_LINK_SOCKET", &socket)
        .env("HOME", dir.path())
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let req = next_of(&mut out, "adb-port");
    let id = req["id"].as_u64().unwrap();
    writeln!(
        to_link,
        r#"{{"kind":"reply","id":{id},"ok":true,"port":41000}}"#
    )
    .unwrap();

    let done = pair.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&done.stdout);
    assert!(done.status.success(), "{stdout}");
    assert!(
        stdout.contains("Already paired. Connected to this device at 127.0.0.1:41000"),
        "{stdout}"
    );
    // No pairing was asked of the host or of adb.
    assert_eq!(
        std::fs::read_to_string(&log).unwrap().trim(),
        "connect 127.0.0.1:41000"
    );
    drop(to_link);
    assert!(link.wait().unwrap().success());
}

#[test]
fn droidc_adb_says_why_without_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let out = droidc_in(dir.path())
        .args(["adb", "pair"])
        .env("DROIDC_HOST_LINK_SOCKET", dir.path().join("none.sock"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("can't reach Selkie"), "{err}");
}

/// Calls the FileChooser backend as xdg-desktop-portal does, on its own thread: the call returns
/// only once the host answers.
fn call_chooser(
    address: &str,
    method: &'static str,
    handle: &'static str,
    options: std::collections::HashMap<&'static str, zbus::zvariant::Value<'static>>,
) -> std::thread::JoinHandle<(
    u32,
    std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
)> {
    let address = address.to_string();
    std::thread::spawn(move || {
        let conn = zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .build()
            .unwrap();
        let handle = zbus::zvariant::ObjectPath::try_from(handle).unwrap();
        let reply = conn
            .call_method(
                Some("org.freedesktop.impl.portal.desktop.droidc"),
                "/org/freedesktop/portal/desktop",
                Some("org.freedesktop.impl.portal.FileChooser"),
                method,
                &(handle, "org.example.App", "", "Pick", options),
            )
            .unwrap();
        reply.body().deserialize().unwrap()
    })
}

#[test]
fn open_and_save_dialogs_go_to_androids_picker() {
    use zbus::zvariant::Value;
    let Some(bus) = Bus::session() else {
        eprintln!("skipped: no dbus-daemon");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let files = dir.path().join("run/droidc-files");
    let mut link = droidc_in(dir.path())
        .arg("host-link")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
        .env("HOME", dir.path())
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_CURRENT_DESKTOP", "GNOME")
        .env("DROIDC_FILES_DIR", &files)
        .env("DROIDC_HOST_LINK_SOCKET", dir.path().join("link.sock"))
        .env("DROIDC_GSETTINGS", "/bin/true")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(link.stdout.take().unwrap());
    let mut answer = |line: String| {
        let stdin = link.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    };
    assert_eq!(next_of(&mut out, "ready")["kind"], "ready");

    // Registered the XDG way.
    let portal = dir
        .path()
        .join("data/xdg-desktop-portal/portals/droidc.portal");
    assert!(std::fs::read_to_string(portal)
        .unwrap()
        .contains("Interfaces=org.freedesktop.impl.portal.FileChooser;"));

    // Open two files with an image filter.
    let filters: Vec<(&str, Vec<(u32, &str)>)> =
        vec![("Images", vec![(0, "*.png"), (1, "image/png")])];
    let opts = std::collections::HashMap::from([
        ("multiple", Value::from(true)),
        ("filters", Value::from(filters)),
    ]);
    let call = call_chooser(
        &bus.address,
        "OpenFile",
        "/org/freedesktop/portal/desktop/request/1_1/a",
        opts,
    );
    let req = next_of(&mut out, "file-chooser");
    assert_eq!(req["mode"], "open");
    assert_eq!(req["multiple"], true);
    assert_eq!(req["filters"][0]["mime_types"][0], "image/png");
    let pick = std::path::PathBuf::from(req["dir"].as_str().unwrap());
    assert!(pick.starts_with(&files) && pick.is_dir(), "{pick:?}");
    std::fs::write(pick.join("a b.png"), b"png").unwrap();
    std::fs::write(pick.join("c.png"), b"png").unwrap();
    answer(format!(
        r#"{{"kind":"file-chooser-result","id":{},"files":[{:?},{:?}]}}"#,
        req["id"],
        pick.join("a b.png").to_str().unwrap(),
        pick.join("c.png").to_str().unwrap()
    ));
    let (response, results) = call.join().unwrap();
    assert_eq!(response, 0);
    let uris = <Vec<String>>::try_from(results["uris"].try_clone().unwrap()).unwrap();
    assert_eq!(uris.len(), 2);
    assert!(
        uris[0].starts_with("file://") && uris[0].ends_with("/a%20b.png"),
        "{uris:?}"
    );

    // A path outside the request's directory is refused.
    let call = call_chooser(
        &bus.address,
        "OpenFile",
        "/org/freedesktop/portal/desktop/request/1_1/b",
        Default::default(),
    );
    let req = next_of(&mut out, "file-chooser");
    answer(format!(
        r#"{{"kind":"file-chooser-result","id":{},"files":["/etc/passwd"]}}"#,
        req["id"]
    ));
    assert_eq!(call.join().unwrap().0, 2);

    // A path in the request directory must name a regular staged file, not a link.
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "outside the picker").unwrap();
    for (method, handle) in [
        (
            "OpenFile",
            "/org/freedesktop/portal/desktop/request/1_1/link_open",
        ),
        (
            "SaveFile",
            "/org/freedesktop/portal/desktop/request/1_1/link_save",
        ),
    ] {
        let call = call_chooser(&bus.address, method, handle, Default::default());
        let req = next_of(&mut out, "file-chooser");
        let target = std::path::Path::new(req["dir"].as_str().unwrap()).join("link.txt");
        std::os::unix::fs::symlink(&outside, &target).unwrap();
        answer(format!(
            r#"{{"kind":"file-chooser-result","id":{},"files":[{:?}]}}"#,
            req["id"],
            target.to_str().unwrap()
        ));
        assert_eq!(call.join().unwrap().0, 2, "{method}");
    }

    // Cancelled on Android.
    let call = call_chooser(
        &bus.address,
        "OpenFile",
        "/org/freedesktop/portal/desktop/request/1_1/c",
        Default::default(),
    );
    let req = next_of(&mut out, "file-chooser");
    answer(format!(
        r#"{{"kind":"file-chooser-result","id":{},"cancelled":true}}"#,
        req["id"]
    ));
    assert_eq!(call.join().unwrap().0, 1);

    // The app gives up: the frontend closes the request, and a late answer is dropped.
    let handle = "/org/freedesktop/portal/desktop/request/1_1/e";
    let call = call_chooser(&bus.address, "OpenFile", handle, Default::default());
    let req = next_of(&mut out, "file-chooser");
    let closer = zbus::blocking::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .unwrap();
    closer
        .call_method(
            Some("org.freedesktop.impl.portal.desktop.droidc"),
            handle,
            Some("org.freedesktop.impl.portal.Request"),
            "Close",
            &(),
        )
        .unwrap();
    assert_eq!(call.join().unwrap().0, 2);
    answer(format!(
        r#"{{"kind":"file-chooser-result","id":{},"cancelled":true}}"#,
        req["id"]
    ));

    // Save: the host names the file; each finished write is reported.
    let opts = std::collections::HashMap::from([("current_name", Value::from("notes.txt"))]);
    let call = call_chooser(
        &bus.address,
        "SaveFile",
        "/org/freedesktop/portal/desktop/request/1_1/d",
        opts,
    );
    let req = next_of(&mut out, "file-chooser");
    assert_eq!(req["mode"], "save");
    assert_eq!(req["current_name"], "notes.txt");
    let target = std::path::PathBuf::from(req["dir"].as_str().unwrap()).join("notes.txt");
    answer(format!(
        r#"{{"kind":"file-chooser-result","id":{},"files":[{:?}]}}"#,
        req["id"],
        target.to_str().unwrap()
    ));
    let (response, results) = call.join().unwrap();
    assert_eq!(response, 0);
    let uris = <Vec<String>>::try_from(results["uris"].try_clone().unwrap()).unwrap();
    assert!(uris[0].ends_with("/notes.txt"));
    std::fs::write(&target, b"hello").unwrap();
    let saved = next_of(&mut out, "file-saved");
    assert_eq!(saved["id"], req["id"]);
    assert_eq!(saved["path"], target.to_str().unwrap());

    drop(link.stdin.take());
    assert!(link.wait().unwrap().success());
}

/// Calls one of the backend's other interfaces as xdg-desktop-portal does, on its own thread.
fn call_backend<B>(
    address: &str,
    interface: &'static str,
    method: &'static str,
    body: B,
) -> std::thread::JoinHandle<
    zbus::Result<(
        u32,
        std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
    )>,
>
where
    B: serde::Serialize + zbus::zvariant::DynamicType + Send + 'static,
{
    let address = address.to_string();
    std::thread::spawn(move || {
        zbus::blocking::connection::Builder::address(address.as_str())?
            .build()?
            .call_method(
                Some("org.freedesktop.impl.portal.desktop.droidc"),
                "/org/freedesktop/portal/desktop",
                Some(interface),
                method,
                &body,
            )?
            .body()
            .deserialize()
    })
}

#[test]
fn the_portals_questions_go_to_the_host() {
    use std::collections::HashMap;
    use zbus::zvariant::{ObjectPath, Value};
    let Some(bus) = Bus::session() else {
        eprintln!("skipped: no dbus-daemon");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let apps = dir.path().join("data/applications");
    std::fs::create_dir_all(&apps).unwrap();
    std::fs::write(
        apps.join("org.example.Viewer.desktop"),
        "[Desktop Entry]\nType=Application\nName=Document Viewer\nExec=viewer %U\n",
    )
    .unwrap();
    let mut link = droidc_in(dir.path())
        .arg("host-link")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
        .env("HOME", dir.path())
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("XDG_DATA_DIRS", dir.path().join("none"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("DROIDC_FILES_DIR", dir.path().join("run/droidc-files"))
        .env("DROIDC_HOST_LINK_SOCKET", dir.path().join("link.sock"))
        .env("DROIDC_GSETTINGS", "/bin/true")
        .env("DROIDC_HOST_ANSWERS", "access,choose-app")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(link.stdout.take().unwrap());
    let mut answer = |line: serde_json::Value| {
        let stdin = link.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    };
    assert_eq!(next_of(&mut out, "ready")["kind"], "ready");
    let portal = dir
        .path()
        .join("data/xdg-desktop-portal/portals/droidc.portal");
    let portal = std::fs::read_to_string(portal).unwrap();
    assert!(
        portal.contains("portal.Access;org.freedesktop.impl.portal.AppChooser;"),
        "{portal}"
    );

    let ask = |path: &'static str| {
        let options = HashMap::from([
            ("icon", Value::from("camera-web-symbolic")),
            ("grant_label", Value::from("Allow")),
        ]);
        call_backend(
            &bus.address,
            "org.freedesktop.impl.portal.Access",
            "AccessDialog",
            (
                ObjectPath::try_from(path).unwrap(),
                "org.example.App",
                "",
                "Allow App to Use the Camera?",
                "App wants\nthe camera",
                "",
                options,
            ),
        )
    };
    // A yes and a no are the portal's to keep.
    for (allowed, response) in [(true, 0), (false, 1)] {
        let call = ask("/org/freedesktop/portal/desktop/request/1_1/a");
        let req = next_of(&mut out, "access");
        assert_eq!(req["what"], "camera");
        assert_eq!(req["app_id"], "org.example.App");
        assert_eq!(req["title"], "Allow App to Use the Camera?");
        assert_eq!(req["subtitle"], "App wants the camera");
        assert_eq!(req["grant_label"], "Allow");
        answer(serde_json::json!({"kind": "access-result", "id": req["id"], "allowed": allowed}));
        assert_eq!(call.join().unwrap().unwrap().0, response);
    }
    // A question that was dismissed isn't.
    let call = ask("/org/freedesktop/portal/desktop/request/1_1/b");
    let req = next_of(&mut out, "access");
    answer(serde_json::json!({"kind": "access-result", "id": req["id"], "cancelled": true}));
    assert!(call.join().unwrap().is_err());
    // Nor is one the app gave up on.
    let path = "/org/freedesktop/portal/desktop/request/1_1/c";
    let call = ask(path);
    next_of(&mut out, "access");
    zbus::blocking::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .unwrap()
        .call_method(
            Some("org.freedesktop.impl.portal.desktop.droidc"),
            path,
            Some("org.freedesktop.impl.portal.Request"),
            "Close",
            &(),
        )
        .unwrap();
    assert!(call.join().unwrap().is_err());

    let call = call_backend(
        &bus.address,
        "org.freedesktop.impl.portal.AppChooser",
        "ChooseApplication",
        (
            ObjectPath::try_from("/org/freedesktop/portal/desktop/request/1_1/d").unwrap(),
            "org.example.App",
            "",
            vec!["org.example.Viewer", "org.example.Unknown"],
            HashMap::from([
                ("last_choice", Value::from("org.example.Unknown")),
                ("filename", Value::from("notes.pdf")),
                ("activation_token", Value::from("token")),
            ]),
        ),
    );
    let req = next_of(&mut out, "choose-app");
    assert_eq!(
        req["apps"],
        serde_json::json!([
            {"id": "org.example.Viewer", "name": "Document Viewer"},
            {"id": "org.example.Unknown", "name": "org.example.Unknown"},
        ])
    );
    assert_eq!(req["last"], "org.example.Unknown");
    assert_eq!(req["opens"], "notes.pdf");
    answer(serde_json::json!(
        {"kind": "choose-app-result", "id": req["id"], "app": "org.example.Viewer"}
    ));
    let (response, results) = call.join().unwrap().unwrap();
    assert_eq!(response, 0);
    let result = |k: &str| String::try_from(results[k].try_clone().unwrap()).unwrap();
    assert_eq!(result("choice"), "org.example.Viewer");
    assert_eq!(result("activation_token"), "token");

    drop(link.stdin.take());
    assert!(link.wait().unwrap().success());
}

#[test]
fn simulated_flatpak_registration_gets_picks_through_the_document_store() {
    use std::os::fd::AsFd;
    use zbus::zvariant::{Fd, OwnedValue, Value};
    let Some(bus) = Bus::session() else {
        eprintln!("skipped: no dbus-daemon");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let files = dir.path().join("run/droidc-files");
    let runtime = dir.path().join("rt");
    std::fs::create_dir_all(&runtime).unwrap();
    let mut link = droidc_in(dir.path())
        .arg("host-link")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
        .env("HOME", dir.path())
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_CURRENT_DESKTOP", "GNOME")
        .env("DROIDC_FILES_DIR", &files)
        .env("DROIDC_DOCUMENTS", "on")
        .env("FLATPAK_SYSTEM_DIR", dir.path().join("flatpak"))
        .env("FLATPAK_USER_DIR", dir.path().join("flatpak-user"))
        .env("DROIDC_HOST_LINK_SOCKET", dir.path().join("link.sock"))
        .env("DROIDC_GSETTINGS", "/bin/true")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::fs::create_dir_all(dir.path().join("flatpak/app/org.example.Installed")).unwrap();
    let mut out = BufReader::new(link.stdout.take().unwrap());
    let mut answer = |line: String| {
        let stdin = link.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    };
    assert_eq!(next_of(&mut out, "ready")["kind"], "ready");
    let conn = zbus::blocking::connection::Builder::address(bus.address.as_str())
        .unwrap()
        .build()
        .unwrap();
    let documents = zbus::blocking::Proxy::new(
        &conn,
        "org.freedesktop.portal.Documents",
        "/org/freedesktop/portal/documents",
        "org.freedesktop.portal.Documents",
    )
    .unwrap();

    // `flatpak run` asks for the mount point, then binds `by-app/<app>`, which must be there.
    let mount: Vec<u8> = documents.call("GetMountPoint", &()).unwrap();
    let mount = std::path::PathBuf::from(String::from_utf8(mount).unwrap().trim_end_matches('\0'));
    assert_eq!(mount, runtime.join("doc"));
    assert!(mount.join("by-app/org.example.Installed").is_dir());

    // Simulate the frontend registering an Open pick; this does not test its caller identification.
    let opened = call_chooser(
        &bus.address,
        "OpenFile",
        "/org/freedesktop/portal/desktop/request/1_1/d1",
        std::collections::HashMap::new(),
    );
    let req = next_of(&mut out, "file-chooser");
    let pick_dir = std::path::PathBuf::from(req["dir"].as_str().unwrap());
    std::fs::write(pick_dir.join("notes.txt"), "from Android").unwrap();
    answer(format!(
        r#"{{"kind":"file-chooser-result","id":"{}","files":["{}"]}}"#,
        req["id"].as_str().unwrap(),
        pick_dir.join("notes.txt").display()
    ));
    assert_eq!(opened.join().unwrap().0, 0);
    let picked = std::fs::File::open(pick_dir.join("notes.txt")).unwrap();
    let (ids, _): (Vec<String>, std::collections::HashMap<String, OwnedValue>) = documents
        .call(
            "AddFull",
            &(vec![Fd::from(picked.as_fd())], 1u32, "", vec!["read"]),
        )
        .unwrap();
    let id = &ids[0];
    let () = documents
        .call(
            "GrantPermissions",
            &(id.as_str(), "org.example.App", vec!["read"]),
        )
        .unwrap();
    // The app's view (what flatpak binds at /run/flatpak/doc) and the portal's path both reach it.
    let app_view = mount.join("by-app/org.example.App");
    assert_eq!(
        std::fs::read_to_string(app_view.join(id).join("notes.txt")).unwrap(),
        "from Android"
    );
    assert_eq!(
        std::fs::read_to_string(mount.join(id).join("notes.txt")).unwrap(),
        "from Android"
    );
    let listed: std::collections::HashMap<String, Vec<u8>> =
        documents.call("List", &("org.example.App",)).unwrap();
    assert!(listed.contains_key(id));

    // A file that Android's picker didn't deliver stays where it is.
    std::fs::write(dir.path().join("mine.txt"), "mine").unwrap();
    let mine = std::fs::File::open(dir.path().join("mine.txt")).unwrap();
    let refused: zbus::Result<(Vec<String>, std::collections::HashMap<String, OwnedValue>)> =
        documents.call(
            "AddFull",
            &(
                vec![Fd::from(mine.as_fd())],
                0u32,
                "org.example.App",
                vec!["read"],
            ),
        );
    assert!(refused.is_err());
    assert!(dir.path().join("mine.txt").is_file());

    // Named registration must not create files outside the picker.
    let outside = std::fs::File::open(dir.path()).unwrap();
    let refused: zbus::Result<(String, std::collections::HashMap<String, OwnedValue>)> = documents
        .call(
            "AddNamedFull",
            &(
                Fd::from(outside.as_fd()),
                b"not-a-pick.txt\0".to_vec(),
                0u32,
                "org.example.App",
                vec!["read", "write"],
            ),
        );
    assert!(refused.is_err());
    assert!(!dir.path().join("not-a-pick.txt").exists());

    // A save: the app writes inside its sandbox, and the host still hears about it.
    let mut opts = std::collections::HashMap::new();
    opts.insert("current_name", Value::from("out.txt"));
    let saved = call_chooser(
        &bus.address,
        "SaveFile",
        "/org/freedesktop/portal/desktop/request/1_1/d2",
        opts,
    );
    let req = next_of(&mut out, "file-chooser");
    let save_dir = std::path::PathBuf::from(req["dir"].as_str().unwrap());
    let save_id = req["id"].as_str().unwrap().to_string();
    answer(format!(
        r#"{{"kind":"file-chooser-result","id":"{save_id}","files":["{}"]}}"#,
        save_dir.join("out.txt").display()
    ));
    assert_eq!(saved.join().unwrap().0, 0);
    let parent = std::fs::File::open(&save_dir).unwrap();
    let register_save = || -> (String, std::collections::HashMap<String, OwnedValue>) {
        documents
            .call(
                "AddNamedFull",
                &(
                    Fd::from(parent.as_fd()),
                    b"out.txt\0".to_vec(),
                    7u32, // REUSE_EXISTING | PERSISTENT | AS_NEEDED_BY_APP
                    "org.example.App",
                    vec!["read", "write"],
                ),
            )
            .unwrap()
    };
    let (doc, _) = register_save();
    assert_eq!(register_save().0, doc);
    std::fs::write(
        app_view.join(&doc).join("out.txt"),
        "written in the sandbox",
    )
    .unwrap();
    let line = next_of(&mut out, "file-saved");
    assert_eq!(line["id"], save_id.as_str());
    // The host reads it back through the path it was given.
    assert_eq!(
        std::fs::read_to_string(save_dir.join("out.txt")).unwrap(),
        "written in the sandbox"
    );
    // Editors can save by atomically replacing the file, rather than writing it in place.
    let temp = app_view.join(&doc).join("out.txt.tmp");
    std::fs::write(&temp, "atomically replaced").unwrap();
    std::fs::rename(temp, app_view.join(&doc).join("out.txt")).unwrap();
    let line = next_of(&mut out, "file-saved");
    assert_eq!(line["id"], save_id.as_str());
    assert_eq!(
        std::fs::read_to_string(save_dir.join("out.txt")).unwrap(),
        "atomically replaced"
    );
    drop(link.stdin.take());
    let _ = link.wait();
}

/// `droidc host-link` on `socket` with no session bus, as the host starts it; returns it once `ready`.
fn link_at(
    socket: &std::path::Path,
    dir: &std::path::Path,
) -> (std::process::Child, BufReader<std::process::ChildStdout>) {
    let mut link = droidc_in(dir)
        .arg("host-link")
        .env("DROIDC_HOST_LINK_SOCKET", socket)
        .env("DROIDC_GSETTINGS", "/bin/true")
        .env("HOME", dir)
        .env("XDG_DATA_HOME", dir.join("data"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}/no-bus", dir.display()),
        )
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            format!("unix:path={}/no-bus", dir.display()),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(link.stdout.take().unwrap());
    assert_eq!(next_json(&mut out)["kind"], "ready");
    (link, out)
}

/// `droidc open` from a terminal: no session bus, only the link's socket.
fn open_from_terminal(
    socket: &std::path::Path,
    dir: &std::path::Path,
    uri: &str,
) -> std::process::Output {
    droidc_in(dir)
        .args(["open", uri])
        .env("DROIDC_HOST_LINK_SOCKET", socket)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}/no-bus", dir.display()),
        )
        .output()
        .unwrap()
}

/// The next line to the host that isn't about sensors.
fn next_open_uri(out: &mut impl BufRead) -> serde_json::Value {
    loop {
        let v = next_json(out);
        if v["kind"] == "open-uri" {
            return v;
        }
    }
}

#[test]
fn droidc_open_reaches_the_host_through_the_socket_without_a_bus() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("link.sock");
    let (mut link, mut out) = link_at(&socket, dir.path());

    let ok = open_from_terminal(&socket, dir.path(), "https://example.org/login?code=1");
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let msg = next_open_uri(&mut out);
    assert_eq!(msg["uri"], "https://example.org/login?code=1", "{msg}");
    assert!(
        msg.get("id").is_none(),
        "the host's open-uri line is the bus one: {msg}"
    );

    // Asked straight at the socket, a scheme Android isn't given is refused there.
    {
        let mut s = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        writeln!(s, r#"{{"kind":"open-uri","uri":"file:///etc/passwd"}}"#).unwrap();
        let mut reply = String::new();
        BufReader::new(&s).read_line(&mut reply).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["ok"], false, "{reply}");
    }

    drop(link.stdin.take());
    assert!(link.wait().unwrap().success());
    assert!(!socket.exists(), "the link removes its socket when it ends");
}

#[test]
fn droidc_open_fails_fast_without_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let started = std::time::Instant::now();
    let out = open_from_terminal(
        &dir.path().join("none.sock"),
        dir.path(),
        "https://example.org/",
    );
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("can't reach Selkie"), "{err}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
}

#[test]
fn a_link_ending_leaves_the_socket_to_the_links_still_running() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("link.sock");
    let (mut older, older_out) = link_at(&socket, dir.path());
    let (mut newer, mut newer_out) = link_at(&socket, dir.path());

    // The newer link took the socket over; the older one ending leaves it alone.
    drop(older.stdin.take());
    assert!(older.wait().unwrap().success());
    assert!(
        socket.exists(),
        "the older link removed the newer one's socket"
    );
    let ok = open_from_terminal(&socket, dir.path(), "https://example.org/newer");
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(
        next_open_uri(&mut newer_out)["uri"],
        "https://example.org/newer"
    );
    drop(older_out);

    // A third link, then the newest ends: the one still running binds the socket again.
    let (mut third, third_out) = link_at(&socket, dir.path());
    drop(third.stdin.take());
    assert!(third.wait().unwrap().success());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut last = None;
    while std::time::Instant::now() < deadline {
        let o = open_from_terminal(&socket, dir.path(), "https://example.org/again");
        if o.status.success() {
            last = None;
            break;
        }
        last = Some(String::from_utf8_lossy(&o.stderr).to_string());
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert!(last.is_none(), "no link took the socket back: {last:?}");
    assert_eq!(
        next_open_uri(&mut newer_out)["uri"],
        "https://example.org/again"
    );
    drop(third_out);

    drop(newer.stdin.take());
    assert!(newer.wait().unwrap().success());
    assert!(
        !socket.exists(),
        "the last link removes its socket when it ends"
    );
}

#[test]
fn storage_from_the_host_becomes_xdg_user_dirs_and_bookmarks() {
    let dir = tempfile::tempdir().unwrap();
    // As the guest sees it: storage paths with a symlink on them are refused.
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let home = root.join("home");
    let vol = root.join("media/Internal storage");
    std::fs::create_dir_all(vol.join("Download")).unwrap();
    std::fs::create_dir_all(home.join(".config")).unwrap();
    std::fs::write(
        home.join(".config/user-dirs.dirs"),
        "XDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n",
    )
    .unwrap();
    let run = |line: &str| {
        let mut child = droidc_in(dir.path())
            .arg("host-link")
            .env("DROIDC_GSETTINGS", "true")
            .env("HOME", &home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .env_remove("DBUS_SYSTEM_BUS_ADDRESS")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/no-bus", dir.path().display()),
            )
            .env("DROIDC_HOST_LINK_SOCKET", dir.path().join("link.sock"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{line}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let v = vol.display();
    run(&format!(
        r#"{{"kind":"storage","volumes":[{{"label":"Internal storage","path":"{v}","primary":true}}],"user_dirs":{{"DOWNLOAD":"{v}/Download"}}}}"#
    ));
    let dirs = std::fs::read_to_string(home.join(".config/user-dirs.dirs")).unwrap();
    assert_eq!(dirs, format!("XDG_DOWNLOAD_DIR=\"{v}/Download\"\n"));
    let marks = std::fs::read_to_string(home.join(".config/gtk-3.0/bookmarks")).unwrap();
    assert!(
        marks.ends_with("Internal%20storage Internal storage\n"),
        "{marks}"
    );

    // Access revoked in a later session: the guest's own Downloads comes back.
    run(r#"{"kind":"storage"}"#);
    let dirs = std::fs::read_to_string(home.join(".config/user-dirs.dirs")).unwrap();
    assert_eq!(dirs, "XDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n");
    assert!(!home.join(".local/state/droidc/storage.json").exists());
}

/// `droidc usb ARGS` from a terminal, with `--json` first when asked.
fn usb_from_terminal(
    socket: &std::path::Path,
    dir: &std::path::Path,
    json: bool,
    args: &[&str],
) -> std::process::Child {
    let mut c = droidc_in(dir);
    if json {
        c.arg("--json");
    }
    c.arg("usb")
        .args(args)
        .env("DROIDC_HOST_LINK_SOCKET", socket)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn reply(to_link: &mut impl Write, id: u64, rest: &str) {
    writeln!(to_link, r#"{{"kind":"reply","id":{id},{rest}}}"#).unwrap();
}

const PIXEL: &str = r#"{"bus":1,"dev":5,"vendor_id":6353,"product_id":20192,"manufacturer":"Google","product":"Pixel 9","serial":"ABC","allowed":false}"#;
const HUB: &str = r#"{"bus":2,"dev":1,"vendor_id":7531,"product_id":2,"allowed":true}"#;
const PHONE: &str = r#"{"bus":1,"dev":6,"vendor_id":4817,"product_id":4660,"allowed":false}"#;

#[test]
fn droidc_usb_list_prints_the_devices_the_host_reports() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("link.sock");
    let (mut link, mut out) = link_at(&socket, dir.path());
    let mut to_link = link.stdin.take().unwrap();

    let usb = usb_from_terminal(&socket, dir.path(), false, &["list"]);
    let req = next_of(&mut out, "usb-list");
    assert_eq!(req.as_object().unwrap().len(), 2, "{req}");
    reply(
        &mut to_link,
        req["id"].as_u64().unwrap(),
        &format!(r#""ok":true,"devices":[{PIXEL},{HUB}]"#),
    );
    let done = usb.wait_with_output().unwrap();
    assert!(done.status.success(), "{done:?}");
    assert_eq!(
        String::from_utf8_lossy(&done.stdout),
        "Bus 001 Device 005: ID 18d1:4ee0 Google Pixel 9 [not allowed]\n\
         Bus 002 Device 001: ID 1d6b:0002 [allowed]\n"
    );

    // The same, as the result line.
    let usb = usb_from_terminal(&socket, dir.path(), true, &["list"]);
    let req = next_of(&mut out, "usb-list");
    reply(
        &mut to_link,
        req["id"].as_u64().unwrap(),
        &format!(r#""ok":true,"devices":[{PIXEL}]"#),
    );
    let done = usb.wait_with_output().unwrap();
    assert!(done.status.success(), "{done:?}");
    let stdout = String::from_utf8_lossy(&done.stdout);
    let last: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(last["event"], "result");
    assert_eq!(last["ok"], true);
    assert_eq!(
        last["data"]["devices"][0],
        serde_json::from_str::<serde_json::Value>(PIXEL).unwrap()
    );

    // The host refusing is the command's error.
    let usb = usb_from_terminal(&socket, dir.path(), false, &["list"]);
    let req = next_of(&mut out, "usb-list");
    reply(
        &mut to_link,
        req["id"].as_u64().unwrap(),
        r#""ok":false,"error":"Android has no USB host here""#,
    );
    let done = usb.wait_with_output().unwrap();
    assert!(!done.status.success());
    assert!(
        String::from_utf8_lossy(&done.stderr).contains("Android has no USB host here"),
        "{done:?}"
    );

    drop(to_link);
    assert!(link.wait().unwrap().success());
}

#[test]
fn droidc_usb_ask_prompts_for_each_device_that_is_not_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("link.sock");
    let (mut link, mut out) = link_at(&socket, dir.path());
    let mut to_link = link.stdin.take().unwrap();

    // By VID:PID, one match: the host is asked for that bus and device number, with progress between.
    let usb = usb_from_terminal(&socket, dir.path(), false, &["ask", "18d1:4ee0"]);
    let req = next_of(&mut out, "usb-list");
    reply(
        &mut to_link,
        req["id"].as_u64().unwrap(),
        &format!(r#""ok":true,"devices":[{PHONE},{PIXEL},{HUB}]"#),
    );
    let req = next_of(&mut out, "usb-ask");
    assert_eq!(
        (req["bus"].as_u64(), req["dev"].as_u64()),
        (Some(1), Some(5)),
        "{req}"
    );
    assert_eq!(req.as_object().unwrap().len(), 4, "{req}");
    let id = req["id"].as_u64().unwrap();
    writeln!(
        to_link,
        r#"{{"kind":"progress","id":{id},"message":"Tap Allow on the prompt."}}"#
    )
    .unwrap();
    reply(&mut to_link, id, r#""ok":true,"allowed":true"#);
    let done = usb.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&done.stdout);
    let stderr = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{stdout}{stderr}");
    assert!(stderr.contains("Tap Allow on the prompt."), "{stderr}");
    assert_eq!(
        stdout,
        "Bus 001 Device 005: ID 18d1:4ee0 Google Pixel 9 [allowed] (answered)\n"
    );

    // BUS:DEV for a device that is already allowed: nothing is asked of Android.
    let usb = usb_from_terminal(&socket, dir.path(), false, &["ask", "2:1"]);
    let req = next_of(&mut out, "usb-list");
    reply(
        &mut to_link,
        req["id"].as_u64().unwrap(),
        &format!(r#""ok":true,"devices":[{PIXEL},{HUB}]"#),
    );
    let done = usb.wait_with_output().unwrap();
    assert!(done.status.success(), "{done:?}");
    assert_eq!(
        String::from_utf8_lossy(&done.stdout),
        "Bus 002 Device 001: ID 1d6b:0002 [allowed] (already allowed)\n"
    );

    // No selector: every device that isn't allowed, in turn; a refusal makes the exit status 1.
    let usb = usb_from_terminal(&socket, dir.path(), true, &["ask"]);
    let req = next_of(&mut out, "usb-list");
    reply(
        &mut to_link,
        req["id"].as_u64().unwrap(),
        &format!(r#""ok":true,"devices":[{PHONE},{HUB},{PIXEL}]"#),
    );
    let req = next_of(&mut out, "usb-ask");
    assert_eq!(
        (req["bus"].as_u64(), req["dev"].as_u64()),
        (Some(1), Some(6)),
        "{req}"
    );
    reply(
        &mut to_link,
        req["id"].as_u64().unwrap(),
        r#""ok":true,"allowed":false"#,
    );
    let req = next_of(&mut out, "usb-ask");
    assert_eq!(
        (req["bus"].as_u64(), req["dev"].as_u64()),
        (Some(1), Some(5)),
        "{req}"
    );
    reply(
        &mut to_link,
        req["id"].as_u64().unwrap(),
        r#""ok":true,"allowed":true"#,
    );
    let done = usb.wait_with_output().unwrap();
    assert_eq!(done.status.code(), Some(1), "{done:?}");
    let stdout = String::from_utf8_lossy(&done.stdout);
    let last: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(last["ok"], true, "{last}");
    let got: Vec<_> = last["data"]["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["bus"].as_u64().unwrap(),
                d["dev"].as_u64().unwrap(),
                d["allowed"].as_bool().unwrap(),
                d["already"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (1, 6, false, false),
            (2, 1, true, true),
            (1, 5, true, false)
        ]
    );
    assert!(
        stdout
            .lines()
            .any(|l| l.contains(r#""event":"log""#) && l.contains("Asking Android")),
        "{stdout}"
    );

    // A host error while the prompt is up is the command's error.
    let usb = usb_from_terminal(&socket, dir.path(), false, &["ask", "1:5"]);
    let req = next_of(&mut out, "usb-list");
    reply(
        &mut to_link,
        req["id"].as_u64().unwrap(),
        &format!(r#""ok":true,"devices":[{PIXEL}]"#),
    );
    let req = next_of(&mut out, "usb-ask");
    reply(
        &mut to_link,
        req["id"].as_u64().unwrap(),
        r#""ok":false,"error":"the device was unplugged""#,
    );
    let done = usb.wait_with_output().unwrap();
    assert_eq!(done.status.code(), Some(1), "{done:?}");
    assert!(
        String::from_utf8_lossy(&done.stderr).contains("the device was unplugged"),
        "{done:?}"
    );

    drop(to_link);
    assert!(link.wait().unwrap().success());
}

#[test]
fn droidc_usb_ask_for_a_device_that_is_not_there_fails_without_asking() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("link.sock");
    let (mut link, mut out) = link_at(&socket, dir.path());
    let mut to_link = link.stdin.take().unwrap();

    let usb = usb_from_terminal(&socket, dir.path(), false, &["ask", "9:9"]);
    let req = next_of(&mut out, "usb-list");
    reply(
        &mut to_link,
        req["id"].as_u64().unwrap(),
        &format!(r#""ok":true,"devices":[{PIXEL}]"#),
    );
    let done = usb.wait_with_output().unwrap();
    assert_eq!(done.status.code(), Some(1), "{done:?}");
    assert!(
        String::from_utf8_lossy(&done.stderr).contains("no USB device 9:9"),
        "{done:?}"
    );

    // A selector that isn't one never reaches the host.
    let usb = usb_from_terminal(&socket, dir.path(), false, &["ask", "pixel"]);
    let done = usb.wait_with_output().unwrap();
    assert_eq!(done.status.code(), Some(1), "{done:?}");
    assert!(
        String::from_utf8_lossy(&done.stderr).contains("neither BUS:DEV"),
        "{done:?}"
    );

    // Another client kind is still refused at the socket.
    {
        let mut s = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        writeln!(s, r#"{{"kind":"usb-open","bus":1,"dev":5}}"#).unwrap();
        let mut r = String::new();
        BufReader::new(&s).read_line(&mut r).unwrap();
        let r: serde_json::Value = serde_json::from_str(&r).unwrap();
        assert_eq!(r["ok"], false, "{r}");
    }

    drop(to_link);
    assert!(link.wait().unwrap().success());
}

#[test]
fn droidc_usb_says_why_without_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let usb = usb_from_terminal(&dir.path().join("none.sock"), dir.path(), false, &["list"]);
    let done = usb.wait_with_output().unwrap();
    assert!(!done.status.success());
    assert!(
        String::from_utf8_lossy(&done.stderr).contains("can't reach Selkie"),
        "{done:?}"
    );
}
