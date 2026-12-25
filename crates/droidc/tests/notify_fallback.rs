//! A container with no shell (terminals only): `droidc host-link` is the notification server itself,
//! so `notify-send` works and the notification reaches the host. Needs `dbus-daemon`; skipped without.

#![cfg(unix)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::zvariant::Value;

const NAME: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ok() {
        assert!(Instant::now() < deadline, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_container_without_a_shell_still_notifies() {
    let dir = tempfile::tempdir().unwrap();
    let addr = format!("unix:path={}", dir.path().join("bus").display());
    let Some(_daemon) = droidc::test_support::BusGuard::session_at(&dir.path().join("bus")) else {
        eprintln!("skipped: no dbus-daemon");
        return;
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_droidc"));
    droidc::test_support::private_session(&mut child, &dir.path().join("run"), &addr);
    let mut child = child
        .arg("host-link")
        .env("DROIDC_GSETTINGS", "true")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, lines) = mpsc::channel();
    let out = BufReader::new(child.stdout.take().unwrap());
    std::thread::spawn(move || {
        for l in out.lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&l) {
                let _ = tx.send(v);
            }
        }
    });
    let stderr = Arc::new(Mutex::new(String::new()));
    let err = BufReader::new(child.stderr.take().unwrap());
    let e = stderr.clone();
    std::thread::spawn(move || {
        for l in err.lines().map_while(Result::ok) {
            e.lock().unwrap().push_str(&(l + "\n"));
        }
    });
    let said = |what: &str| stderr.lock().unwrap().contains(what);
    wait_until("the monitor", || said("watching the session bus"));
    wait_until("the server", || said("no server in this container"));

    let client = zbus::blocking::connection::Builder::address(addr.as_str())
        .unwrap()
        .build()
        .unwrap();
    let hints: HashMap<&str, Value> = HashMap::new();
    let reply = client
        .call_method(
            Some(NAME),
            PATH,
            Some(NAME),
            "Notify",
            &(
                "build",
                0u32,
                "",
                "Build finished",
                "in 4 min",
                Vec::<&str>::new(),
                hints,
                -1i32,
            ),
        )
        .unwrap();
    let (id,): (u32,) = reply.body().deserialize().unwrap();
    assert_ne!(id, 0);
    let deadline = Instant::now() + Duration::from_secs(20);
    let n = loop {
        let v = lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("no notify line from host-link");
        if v["kind"] == "notify" {
            break v;
        }
    };
    assert_eq!(n["key"], format!("fdo:{id}"));
    assert_eq!(n["title"], "Build finished");
    assert_eq!(n["body"], "in 4 min");

    // A shell that starts later and queues for the name gets it.
    let shell = zbus::blocking::connection::Builder::address(addr.as_str())
        .unwrap()
        .build()
        .unwrap();
    let queue = zbus::fdo::RequestNameFlags::AllowReplacement.into();
    shell.request_name_with_flags(NAME, queue).unwrap();
    wait_until("the hand-over", || said("another server took"));
    let bus = zbus::blocking::fdo::DBusProxy::new(&client).unwrap();
    let owner = bus
        .get_name_owner(zbus::names::BusName::try_from(NAME).unwrap())
        .unwrap();
    assert_eq!(owner.as_str(), shell.unique_name().unwrap().as_str());

    let _ = child.kill();
    let _ = child.wait();
}
