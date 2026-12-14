//! `droidc host-link`'s notification mirror against a real session bus: a fake GNOME Shell owns both
//! notification services, a client posts through each, and the link reports them on stdout; taps and
//! dismissals from the host reach the app and the shell. Needs `dbus-daemon`; skipped without it.

#![cfg(unix)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use zbus::zvariant::{OwnedValue, Value};

fn have(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

type Log = Arc<Mutex<Vec<String>>>;

struct Fdo {
    log: Log,
}

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Fdo {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app_name: String,
        replaces_id: u32,
        _app_icon: String,
        summary: String,
        _body: String,
        _actions: Vec<String>,
        _hints: HashMap<String, OwnedValue>,
        _timeout: i32,
    ) -> u32 {
        self.log.lock().unwrap().push(format!("notify {summary}"));
        if replaces_id != 0 {
            replaces_id
        } else {
            7
        }
    }

    fn close_notification(&self, id: u32) {
        self.log.lock().unwrap().push(format!("close {id}"));
    }

    #[zbus(signal)]
    async fn notification_closed(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        id: u32,
        reason: u32,
    ) -> zbus::Result<()>;
}

struct Gtk {
    log: Log,
}

#[zbus::interface(name = "org.gtk.Notifications")]
impl Gtk {
    fn add_notification(&self, app_id: String, id: String, _n: HashMap<String, OwnedValue>) {
        self.log.lock().unwrap().push(format!("add {app_id} {id}"));
    }

    fn remove_notification(&self, app_id: String, id: String) {
        self.log
            .lock()
            .unwrap()
            .push(format!("remove {app_id} {id}"));
    }
}

struct App {
    log: Log,
}

#[zbus::interface(name = "org.freedesktop.Application")]
impl App {
    fn activate(&self, _platform: HashMap<String, OwnedValue>) {
        self.log.lock().unwrap().push("activate".into());
    }

    fn activate_action(
        &self,
        name: String,
        params: Vec<OwnedValue>,
        _platform: HashMap<String, OwnedValue>,
    ) {
        let params: Vec<String> = params
            .iter()
            .map(|p| match &**p {
                Value::Str(s) => s.to_string(),
                Value::Value(v) => format!("{v}"),
                v => format!("{v}"),
            })
            .collect();
        self.log
            .lock()
            .unwrap()
            .push(format!("action {name} {}", params.join(",")));
    }
}

fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ok() {
        assert!(Instant::now() < deadline, "gave up waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Reads stdout lines until one satisfies `want`, or fails after a while.
fn wait_for(
    lines: &mpsc::Receiver<serde_json::Value>,
    want: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let v = lines
            .recv_timeout(left)
            .expect("no matching line from host-link");
        if want(&v) {
            return v;
        }
    }
}

/// A fake shell and app on a private bus, and a `droidc host-link` watching it.
struct Rig {
    dir: tempfile::TempDir,
    _daemon: droidc::test_support::BusGuard,
    shell: zbus::blocking::Connection,
    shell_log: Log,
    app_log: Log,
    _app: zbus::blocking::Connection,
    child: std::process::Child,
    lines: mpsc::Receiver<serde_json::Value>,
    stderr: Arc<Mutex<String>>,
    client: zbus::blocking::Connection,
}

/// `gsettings` is what host-link reads settings with (`DROIDC_GSETTINGS`). `None` without `dbus-daemon`.
fn rig(gsettings: &std::path::Path) -> Option<Rig> {
    if !have("dbus-daemon") {
        eprintln!("skipped: no dbus-daemon");
        return None;
    }
    let dir = tempfile::tempdir().unwrap();
    let addr = format!("unix:path={}", dir.path().join("bus").display());
    let Some(daemon) = droidc::test_support::BusGuard::session_at(&dir.path().join("bus")) else {
        eprintln!("skipped: no dbus-daemon");
        return None;
    };

    let shell_log: Log = Arc::default();
    let shell = zbus::blocking::connection::Builder::address(addr.as_str())
        .unwrap()
        .name("org.freedesktop.Notifications")
        .unwrap()
        .name("org.gtk.Notifications")
        .unwrap()
        .serve_at(
            "/org/freedesktop/Notifications",
            Fdo {
                log: shell_log.clone(),
            },
        )
        .unwrap()
        .serve_at(
            "/org/gtk/Notifications",
            Gtk {
                log: shell_log.clone(),
            },
        )
        .unwrap()
        .build()
        .unwrap();
    let app_log: Log = Arc::default();
    let app = zbus::blocking::connection::Builder::address(addr.as_str())
        .unwrap()
        .name("org.example.Chat-App")
        .unwrap()
        .serve_at(
            "/org/example/Chat_App",
            App {
                log: app_log.clone(),
            },
        )
        .unwrap()
        .build()
        .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_droidc"));
    // host-link restarts xdg-desktop-portal through `systemctl --user`: keep it off the real session.
    droidc::test_support::private_session(&mut child, &dir.path().join("run"), &addr);
    let mut child = child
        .arg("host-link")
        .env("DROIDC_GSETTINGS", gsettings)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, lines) = mpsc::channel();
    let out = BufReader::new(child.stdout.take().unwrap());
    std::thread::spawn(move || {
        for l in out.lines() {
            let Ok(l) = l else { break };
            let _ = tx.send(serde_json::from_str::<serde_json::Value>(&l).unwrap());
        }
    });
    let stderr = Arc::new(Mutex::new(String::new()));
    let err = BufReader::new(child.stderr.take().unwrap());
    let e = stderr.clone();
    std::thread::spawn(move || {
        for l in err.lines() {
            let Ok(l) = l else { break };
            e.lock().unwrap().push_str(&(l + "\n"));
        }
    });
    let ready = wait_for(&lines, |v| v["kind"] == "ready");
    assert!(ready["capabilities"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("notify-progress")));
    wait_until("the monitor", || {
        stderr.lock().unwrap().contains("watching the session bus")
    });

    let client = zbus::blocking::connection::Builder::address(addr.as_str())
        .unwrap()
        .build()
        .unwrap();
    Some(Rig {
        dir,
        _daemon: daemon,
        shell,
        shell_log,
        app_log,
        _app: app,
        child,
        lines,
        stderr,
        client,
    })
}

#[test]
fn guest_notifications_reach_the_host_and_its_taps_come_back() {
    let Some(mut r) = rig(std::path::Path::new("true")) else {
        return;
    };
    let Rig {
        shell,
        shell_log,
        app_log,
        lines,
        stderr,
        client,
        child,
        ..
    } = &mut r;

    // libnotify's way.
    let mut hints: HashMap<&str, Value> = HashMap::new();
    hints.insert("urgency", Value::from(2u8));
    hints.insert("desktop-entry", Value::from("org.gnome.Evolution"));
    let reply = client
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "Evolution",
                0u32,
                "mail-unread",
                "New mail",
                "From Ada",
                vec!["default", "Open"],
                hints,
                -1i32,
            ),
        )
        .unwrap();
    let (id,): (u32,) = reply.body().deserialize().unwrap();
    assert_eq!(id, 7);
    let n = wait_for(lines, |v| v["kind"] == "notify");
    assert_eq!(
        n,
        serde_json::json!({
            "kind": "notify", "key": "fdo:7", "app_id": "org.gnome.Evolution",
            "app_name": "Evolution", "title": "New mail", "body": "From Ada",
            "icon": {"names": ["mail-unread"]}, "priority": "urgent",
            "origin": "desktop", "lock_screen": "hide-content",
        })
    );

    // GNotification's way, with a reply button.
    let mut button: HashMap<&str, Value> = HashMap::new();
    button.insert("label", Value::from("Reply"));
    button.insert("action", Value::from("app.reply"));
    button.insert("target", Value::from("room-1"));
    button.insert("purpose", Value::from("im.reply-with-text"));
    let mut note: HashMap<&str, Value> = HashMap::new();
    note.insert("title", Value::from("Ada"));
    note.insert("body", Value::from("Lunch?"));
    note.insert("buttons", Value::from(vec![button]));
    client
        .call_method(
            Some("org.gtk.Notifications"),
            "/org/gtk/Notifications",
            Some("org.gtk.Notifications"),
            "AddNotification",
            &("org.example.Chat-App", "m1", note),
        )
        .unwrap();
    let n = wait_for(lines, |v| v["kind"] == "notify");
    assert_eq!(n["key"], "gtk:org.example.Chat-App/m1");
    assert_eq!(
        n["actions"],
        serde_json::json!([{"id": "0", "label": "Reply", "reply": true}])
    );

    // The host: a reply, a tap on the notification itself, then dismissing the libnotify one.
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"kind":"notification-action","key":"gtk:org.example.Chat-App/m1","action":"0","text":"Sure"}}"#
    )
    .unwrap();
    writeln!(
        stdin,
        r#"{{"kind":"notification-action","key":"gtk:org.example.Chat-App/m1"}}"#
    )
    .unwrap();
    writeln!(stdin, r#"{{"kind":"notification-closed","key":"fdo:7"}}"#).unwrap();
    stdin.flush().unwrap();
    wait_until("the app's actions", || app_log.lock().unwrap().len() >= 2);
    assert_eq!(
        *app_log.lock().unwrap(),
        vec![
            "action reply room-1,Sure".to_string(),
            "activate".to_string()
        ]
    );
    wait_until("the shell to close it", || {
        shell_log.lock().unwrap().iter().any(|l| l == "close 7")
    });

    // The app withdraws its own notification: the host hears of it.
    client
        .call_method(
            Some("org.gtk.Notifications"),
            "/org/gtk/Notifications",
            Some("org.gtk.Notifications"),
            "RemoveNotification",
            &("org.example.Chat-App", "m1"),
        )
        .unwrap();
    let c = wait_for(lines, |v| v["kind"] == "close-notification");
    assert_eq!(c["key"], "gtk:org.example.Chat-App/m1");

    // The shell closing a notification itself (it expired) reaches the host too.
    client
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "",
                0u32,
                "",
                "Second",
                "",
                Vec::<&str>::new(),
                HashMap::<&str, Value>::new(),
                -1i32,
            ),
        )
        .unwrap();
    wait_for(lines, |v| v["kind"] == "notify" && v["title"] == "Second");
    let emitter =
        zbus::object_server::SignalEmitter::new(shell.inner(), "/org/freedesktop/Notifications")
            .unwrap();
    zbus::block_on(Fdo::notification_closed(&emitter, 7, 2)).unwrap();
    let c = wait_for(lines, |v| v["kind"] == "close-notification");
    assert_eq!(c["key"], "fdo:7");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "{}", stderr.lock().unwrap());
}

/// A `gsettings` that answers `list-recursively TARGET` from `<dir>/<target>.list` (`/` and `:` as `_`),
/// follows nothing, and records every `set` in `<dir>/sets`.
fn fake_gsettings(dir: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("gsettings");
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\nd={}\ncase \"$1\" in\n\
             list-recursively) f=\"$d/$(echo \"$2\" | tr '/:' '__').list\"; [ -f \"$f\" ] && cat \"$f\"; exit 0;;\n\
             set) echo \"$*\" >> \"$d/sets\"; exit 0;;\n\
             esac\nexit 0\n",
            dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn notify(
    client: &zbus::blocking::Connection,
    replaces: u32,
    summary: &str,
    app: &str,
    timeout: i32,
    hints: HashMap<&str, Value>,
) {
    let mut hints = hints;
    hints.insert("desktop-entry", Value::from(app.to_string()));
    client
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "App",
                replaces,
                "",
                summary,
                "",
                Vec::<&str>::new(),
                hints,
                timeout,
            ),
        )
        .unwrap();
}

#[test]
fn progress_tags_settings_images_and_reasons() {
    let gdir = tempfile::tempdir().unwrap();
    let gs = fake_gsettings(gdir.path());
    let global = "org.gnome.desktop.notifications";
    let app = |id: &str| {
        format!("org.gnome.desktop.notifications.application__org_gnome_desktop_notifications_application_{id}_.list")
    };
    std::fs::write(
        gdir.path().join(format!("{global}.list")),
        format!("{global} show-banners true\n{global} show-in-lock-screen true\n"),
    )
    .unwrap();
    std::fs::write(
        gdir.path().join(app("org-example-muted")),
        "x enable false\n",
    )
    .unwrap();
    std::fs::write(
        gdir.path().join(app("org-example-quiet")),
        "x show-banners false\nx details-in-lock-screen true\n",
    )
    .unwrap();
    let portal_pid = || {
        Command::new("systemctl")
            .args([
                "--user",
                "show",
                "-p",
                "MainPID",
                "xdg-desktop-portal.service",
            ])
            .output()
            .map(|o| o.stdout)
            .unwrap_or_default()
    };
    let pid_before = portal_pid();
    let Some(mut r) = rig(&gs) else {
        return;
    };
    let Rig {
        dir,
        shell_log,
        lines,
        stderr,
        client,
        child,
        ..
    } = &mut r;

    // An app whose notifications are off in the guest is not sent: the next one is the first line.
    notify(client, 0, "Muted", "org.example.Muted", -1, HashMap::new());

    // A progress update under a stack tag, with a picture, a timeout and the app's own settings.
    let pixels = Value::from((
        2i32,
        1i32,
        6i32,
        false,
        8i32,
        3i32,
        vec![1u8, 2, 3, 4, 5, 6],
    ));
    let hints = |value: i32| {
        let mut h: HashMap<&str, Value> = HashMap::new();
        h.insert("value", Value::from(value));
        h.insert("x-dunst-stack-tag", Value::from("copy"));
        h.insert("transient", Value::from(true));
        h.insert("resident", Value::from(true));
        h.insert("image-data", pixels.clone());
        h
    };
    let sent = Instant::now();
    notify(client, 0, "Copying", "org.example.Quiet", 5000, hints(40));
    let n = wait_for(lines, |v| v["kind"] == "notify");
    assert_eq!(
        n["title"], "Copying",
        "the muted app's notification was sent: {n}"
    );
    assert_eq!(n["key"], "tag:org.example.Quiet/copy");
    assert_eq!(n["origin"], "desktop");
    assert_eq!(
        n["progress"],
        serde_json::json!({"value": 40, "state": "normal"})
    );
    assert_eq!(n["timeout_ms"], 5000);
    assert_eq!(n["transient"], true);
    assert_eq!(n["ongoing"], true);
    assert_eq!(n["silent"], true, "the app's banners are off");
    assert_eq!(
        n["lock_screen"], "show",
        "the app shows details on the lock screen"
    );
    assert!(n["started_at"].as_u64().unwrap() > 0);
    let started = n["started_at"].clone();
    let path = std::path::PathBuf::from(n["image"]["path"].as_str().unwrap());
    assert_eq!(
        path,
        dir.path()
            .join("run/droidc/notifications/tag%3Aorg%2Eexample%2EQuiet%2Fcopy.png")
    );
    assert!(std::fs::read(&path)
        .unwrap()
        .starts_with(&[0x89, b'P', b'N', b'G']));

    // Updates inside a second are coalesced: the last wins, a second later.
    for v in 41..=45 {
        notify(client, 0, "Copying", "org.example.Quiet", 5000, hints(v));
    }
    let n = wait_for(lines, |v| v["kind"] == "notify");
    assert_eq!(n["progress"]["value"], 45);
    assert_eq!(n["started_at"], started);
    assert!(
        sent.elapsed() >= Duration::from_millis(950),
        "held back for a second: {:?}",
        sent.elapsed()
    );
    // Done goes at once.
    let done = Instant::now();
    notify(client, 0, "Copying", "org.example.Quiet", 5000, hints(100));
    let n = wait_for(lines, |v| v["kind"] == "notify");
    assert_eq!(n["progress"]["value"], 100);
    assert!(
        done.elapsed() < Duration::from_millis(700),
        "{:?}",
        done.elapsed()
    );

    // The host's reasons: `expired` only forgets (the shell isn't told), a swipe withdraws it.
    notify(client, 20, "Two", "org.example.Quiet", -1, HashMap::new());
    wait_for(lines, |v| v["kind"] == "notify" && v["key"] == "fdo:20");
    notify(client, 21, "Three", "org.example.Quiet", -1, HashMap::new());
    wait_for(lines, |v| v["kind"] == "notify" && v["key"] == "fdo:21");
    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        r#"{{"kind":"notification-closed","key":"fdo:20","reason":"expired"}}"#
    )
    .unwrap();
    writeln!(stdin, r#"{{"kind":"notification-closed","key":"fdo:21"}}"#).unwrap();
    writeln!(
        stdin,
        r#"{{"kind":"notification-closed","key":"tag:org.example.Quiet/copy","reason":"dismissed"}}"#
    )
    .unwrap();
    // Do Not Disturb puts the user's own `show-banners` (true here) back.
    writeln!(stdin, r#"{{"kind":"do-not-disturb","on":true}}"#).unwrap();
    writeln!(stdin, r#"{{"kind":"do-not-disturb","on":true}}"#).unwrap();
    writeln!(stdin, r#"{{"kind":"do-not-disturb","on":false}}"#).unwrap();
    stdin.flush().unwrap();
    wait_until("the shell to close the dismissed ones", || {
        let log = shell_log.lock().unwrap();
        log.iter().any(|l| l == "close 21") && log.iter().any(|l| l == "close 7")
    });
    assert!(
        !shell_log.lock().unwrap().iter().any(|l| l == "close 20"),
        "an expired one is not withdrawn: {:?}",
        shell_log.lock().unwrap()
    );
    // Taking the tagged one down removed its picture.
    assert!(!path.exists());
    wait_until("do not disturb", || {
        std::fs::read_to_string(gdir.path().join("sets")).is_ok_and(|s| s.lines().count() >= 2)
    });
    let sets = std::fs::read_to_string(gdir.path().join("sets")).unwrap();
    assert_eq!(
        sets.lines().collect::<Vec<_>>(),
        vec![
            "set org.gnome.desktop.notifications show-banners false",
            "set org.gnome.desktop.notifications show-banners true",
        ]
    );

    wait_until("the log line", || {
        stderr.lock().unwrap().contains("do not disturb: off")
    });
    // Said once per change, not for a repeat that changed nothing.
    let said = stderr.lock().unwrap().clone();
    assert_eq!(said.matches("do not disturb: on").count(), 1, "{said}");
    assert_eq!(said.matches("do not disturb: off").count(), 1, "{said}");

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "{}", stderr.lock().unwrap());
    // Nothing here touched the real session's portal.
    assert_eq!(portal_pid(), pid_before);
}
