//! The guest's own notification settings, applied to what is mirrored (design/live-notifications.md,
//! sections 2 and 8).
//!
//! GNOME keeps notification policy in `org.gnome.desktop.notifications` (global) and, per app, in the
//! relocatable `org.gnome.desktop.notifications.application` at
//! `/org/gnome/desktop/notifications/application/<id>/`. They are read and followed through the same
//! `gsettings`-compatible program host-link already writes with (`DROIDC_GSETTINGS`): the values are
//! read once per app and kept up to date by `gsettings monitor`, so no process is started per
//! notification. droidc never creates a per-app entry; a missing entry, key or schema reads as the
//! schema's default.
//!
//! Android's Do Not Disturb is also a write to the global `show-banners`. While droidc holds that key
//! off, the user's own value (read just before) stands in for it, and it is put back when Do Not Disturb
//! ends.

use serde::Serialize;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

const GLOBAL: &str = "org.gnome.desktop.notifications";
const APP_SCHEMA: &str = "org.gnome.desktop.notifications.application";
const APP_PATH: &str = "/org/gnome/desktop/notifications/application";
/// Apps followed live; the rest are read each time they notify.
const MAX_APP_MONITORS: usize = 32;
/// Wait before following a monitor that ran and then stopped.
const RESTART_AFTER: Duration = Duration::from_secs(5);

/// How much of a notification the lock screen may show, least private first, so the most private of
/// several answers is their maximum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum LockScreen {
    Show,
    HideContent,
    Hide,
}

/// The global keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Global {
    pub show_banners: bool,
    pub show_in_lock_screen: bool,
}

impl Default for Global {
    fn default() -> Self {
        Global {
            show_banners: true,
            show_in_lock_screen: true,
        }
    }
}

/// An app's keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppKeys {
    pub enable: bool,
    pub enable_sound_alerts: bool,
    pub show_banners: bool,
    pub show_in_lock_screen: bool,
    pub details_in_lock_screen: bool,
}

impl Default for AppKeys {
    /// The schema's defaults: everything on, but the lock screen hides details.
    fn default() -> Self {
        AppKeys {
            enable: true,
            enable_sound_alerts: true,
            show_banners: true,
            show_in_lock_screen: true,
            details_in_lock_screen: false,
        }
    }
}

/// What the settings say about one notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Verdict {
    /// False when the app's notifications are turned off: nothing is sent.
    pub send: bool,
    pub silent: bool,
    pub lock_screen: LockScreen,
}

/// The decision. `global_banners` is the global `show-banners` as the user set it (see
/// [`GuestSettings::verdict`] for Do Not Disturb); `portal` is what the notification's own
/// `display-hint` asked for.
pub fn decide(
    global_banners: bool,
    global: &Global,
    app: &AppKeys,
    portal: Option<LockScreen>,
) -> Verdict {
    let from_settings = if !global.show_in_lock_screen || !app.show_in_lock_screen {
        LockScreen::Hide
    } else if !app.details_in_lock_screen {
        LockScreen::HideContent
    } else {
        LockScreen::Show
    };
    Verdict {
        send: app.enable,
        silent: !global_banners || !app.show_banners || !app.enable_sound_alerts,
        lock_screen: portal.map_or(from_settings, |p| p.max(from_settings)),
    }
}

/// The id GNOME Shell gives an app in the settings path: the app id without `.desktop`, lowercased,
/// every character but `a-z`, `0-9` and `-` turned into `-`, and repeated dashes squeezed.
pub fn app_settings_id(app_id: &str) -> String {
    let id = app_id.strip_suffix(".desktop").unwrap_or(app_id);
    let mut out = String::with_capacity(id.len());
    for c in id.chars().flat_map(char::to_lowercase) {
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' {
            c
        } else {
            '-'
        };
        if c != '-' || !out.ends_with('-') {
            out.push(c);
        }
    }
    out
}

fn app_target(id: &str) -> String {
    format!("{APP_SCHEMA}:{APP_PATH}/{id}/")
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

impl Global {
    fn set(&mut self, key: &str, v: bool) {
        match key {
            "show-banners" => self.show_banners = v,
            "show-in-lock-screen" => self.show_in_lock_screen = v,
            _ => {}
        }
    }
}

impl AppKeys {
    fn set(&mut self, key: &str, v: bool) {
        match key {
            "enable" => self.enable = v,
            "enable-sound-alerts" => self.enable_sound_alerts = v,
            "show-banners" => self.show_banners = v,
            "show-in-lock-screen" => self.show_in_lock_screen = v,
            "details-in-lock-screen" => self.details_in_lock_screen = v,
            _ => {}
        }
    }
}

/// `gsettings list-recursively` output (`schema key value` per line) as the boolean keys in it.
fn parse_list(out: &str) -> Vec<(String, bool)> {
    out.lines()
        .filter_map(|l| {
            let mut it = l.splitn(3, ' ');
            let (_schema, key, value) = (it.next()?, it.next()?, it.next()?);
            Some((key.to_string(), parse_bool(value)?))
        })
        .collect()
}

/// A `gsettings monitor` line: `key: value`.
fn parse_monitor_line(l: &str) -> Option<(String, bool)> {
    let (key, value) = l.split_once(": ")?;
    Some((key.trim().to_string(), parse_bool(value)?))
}

#[derive(Default)]
struct State {
    global: Global,
    /// Do Not Disturb is holding the global `show-banners` off.
    dnd: bool,
    /// The user's value of it from before.
    saved: Option<bool>,
    apps: HashMap<String, AppKeys>,
    monitors: usize,
}

/// The settings as droidc last saw them.
pub struct GuestSettings {
    program: String,
    state: Mutex<State>,
}

impl GuestSettings {
    /// Reads the global keys and starts following them.
    pub fn start(program: impl Into<String>) -> Arc<Self> {
        let me = Arc::new(GuestSettings {
            program: program.into(),
            state: Mutex::new(State::default()),
        });
        if let Some(keys) = me.list(GLOBAL) {
            let mut st = me.lock();
            for (k, v) in keys {
                st.global.set(&k, v);
            }
        }
        let m = Arc::clone(&me);
        std::thread::spawn(move || {
            m.follow(GLOBAL, |st, k, v| st.global.set(k, v));
        });
        me
    }

    /// The program from `DROIDC_GSETTINGS`, else `gsettings`.
    pub fn start_from_env() -> Arc<Self> {
        Self::start(std::env::var("DROIDC_GSETTINGS").unwrap_or_else(|_| "gsettings".into()))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn list(&self, target: &str) -> Option<Vec<(String, bool)>> {
        let out = Command::new(&self.program)
            .args(["list-recursively", target])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| parse_list(&String::from_utf8_lossy(&out.stdout)))
    }

    /// Runs `gsettings monitor target` and feeds its changes to `apply`, until it can't be run.
    fn follow(self: &Arc<Self>, target: &str, apply: impl Fn(&mut State, &str, bool)) {
        // A program with no `monitor` (or no schema) stops at once and never speaks: give up rather
        // than spin. One that was following and died is tried again.
        while self.monitor_once(target, &apply) {
            std::thread::sleep(RESTART_AFTER);
        }
    }

    /// One run of `gsettings monitor target`. True when it said something before it ended.
    fn monitor_once(&self, target: &str, apply: &impl Fn(&mut State, &str, bool)) -> bool {
        let mut cmd = Command::new(&self.program);
        cmd.args(["monitor", target])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // The child gets SIGTERM when host-link goes, so no monitor outlives it.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: `prctl` is async-signal-safe and touches no memory of ours.
            unsafe {
                cmd.pre_exec(|| {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                    Ok(())
                });
            }
        }
        let Ok(mut child) = cmd.spawn() else {
            return false;
        };
        let mut said = false;
        if let Some(out) = child.stdout.take() {
            for line in BufReader::new(out).lines() {
                let Ok(line) = line else { break };
                if let Some((k, v)) = parse_monitor_line(&line) {
                    said = true;
                    apply(&mut self.lock(), &k, v);
                }
            }
        }
        let _ = child.wait();
        said
    }

    /// The app's keys: from the cache, else read now and (while there is room) followed.
    fn app(self: &Arc<Self>, app_id: &str) -> AppKeys {
        let id = app_settings_id(app_id);
        if id.is_empty() {
            return AppKeys::default();
        }
        if let Some(k) = self.lock().apps.get(&id) {
            return *k;
        }
        let target = app_target(&id);
        let mut keys = AppKeys::default();
        if let Some(list) = self.list(&target) {
            for (k, v) in list {
                keys.set(&k, v);
            }
        }
        let mut st = self.lock();
        let follow = st.monitors < MAX_APP_MONITORS;
        if follow {
            st.monitors += 1;
            st.apps.insert(id.clone(), keys);
        }
        drop(st);
        if follow {
            let me = Arc::clone(self);
            std::thread::spawn(move || {
                me.follow(&target, |st, k, v| {
                    st.apps.entry(id.clone()).or_default().set(k, v);
                });
            });
        }
        keys
    }

    /// What to do with a notification from `app_id` (none when the app is unknown: GNOME applies a
    /// generic policy to those, so only the global keys count).
    pub fn verdict(self: &Arc<Self>, app_id: Option<&str>, portal: Option<LockScreen>) -> Verdict {
        let keys = app_id.map(|a| self.app(a)).unwrap_or_default();
        let st = self.lock();
        // While Do Not Disturb holds `show-banners` off, that isn't the user's doing.
        let banners = if st.dnd {
            st.saved.unwrap_or(true)
        } else {
            st.global.show_banners
        };
        decide(banners, &st.global, &keys, portal)
    }

    /// Android's Do Not Disturb went `on` or off. Returns the value to write to the global
    /// `show-banners`, or `None` when there is nothing to change: off while the user's own value is
    /// already in place.
    pub fn do_not_disturb(&self, on: bool) -> Option<bool> {
        let current = self
            .list(GLOBAL)
            .and_then(|l| l.into_iter().find(|(k, _)| k == "show-banners"))
            .map(|(_, v)| v);
        let mut st = self.lock();
        if on {
            if !st.dnd {
                st.saved = Some(current.unwrap_or(st.global.show_banners));
                st.dnd = true;
            }
            return Some(false);
        }
        let was = st.dnd;
        st.dnd = false;
        match st.saved.take() {
            Some(v) => Some(v),
            // The link restarted while Do Not Disturb was on, so the key may still be ours: banners
            // off with no Do Not Disturb to explain it. Put back the default, as before.
            None if !was && !current.unwrap_or(st.global.show_banners) => Some(true),
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(banners: bool, lock: bool) -> Global {
        Global {
            show_banners: banners,
            show_in_lock_screen: lock,
        }
    }

    #[test]
    fn ids_follow_gnome_shell() {
        assert_eq!(app_settings_id("org.gnome.Fractal"), "org-gnome-fractal");
        assert_eq!(
            app_settings_id("org.gnome.Fractal.desktop"),
            "org-gnome-fractal"
        );
        assert_eq!(app_settings_id("Foo__Bar..baz-"), "foo-bar-baz-");
        assert_eq!(app_settings_id("a--b---c"), "a-b-c");
        assert_eq!(app_settings_id("app_1-2"), "app-1-2");
        assert_eq!(app_settings_id("Ünï"), "-n-");
        assert_eq!(app_settings_id(""), "");
        assert_eq!(
            app_target("org-gnome-fractal"),
            "org.gnome.desktop.notifications.application:/org/gnome/desktop/notifications/application/org-gnome-fractal/"
        );
    }

    #[test]
    fn defaults_hide_content_and_send() {
        let v = decide(true, &Global::default(), &AppKeys::default(), None);
        assert_eq!(
            v,
            Verdict {
                send: true,
                silent: false,
                lock_screen: LockScreen::HideContent
            }
        );
    }

    #[test]
    fn lock_screen_is_the_most_private_answer() {
        let app = AppKeys::default();
        let show = AppKeys {
            details_in_lock_screen: true,
            ..app
        };
        let table: [(Global, AppKeys, Option<LockScreen>, LockScreen); 10] = [
            (g(true, true), show, None, LockScreen::Show),
            (g(true, true), app, None, LockScreen::HideContent),
            (g(true, false), show, None, LockScreen::Hide),
            (
                g(true, true),
                AppKeys {
                    show_in_lock_screen: false,
                    ..show
                },
                None,
                LockScreen::Hide,
            ),
            (
                g(true, true),
                show,
                Some(LockScreen::HideContent),
                LockScreen::HideContent,
            ),
            (
                g(true, true),
                show,
                Some(LockScreen::Hide),
                LockScreen::Hide,
            ),
            (
                g(true, true),
                show,
                Some(LockScreen::Show),
                LockScreen::Show,
            ),
            (
                g(true, true),
                app,
                Some(LockScreen::Show),
                LockScreen::HideContent,
            ),
            (
                g(true, false),
                show,
                Some(LockScreen::HideContent),
                LockScreen::Hide,
            ),
            (g(true, true), app, Some(LockScreen::Hide), LockScreen::Hide),
        ];
        for (i, (global, app, portal, want)) in table.into_iter().enumerate() {
            assert_eq!(
                decide(true, &global, &app, portal).lock_screen,
                want,
                "row {i}"
            );
        }
    }

    #[test]
    fn silent_and_enable_follow_the_keys() {
        let global = Global::default();
        let app = AppKeys::default();
        assert!(!decide(true, &global, &app, None).silent);
        assert!(
            decide(false, &global, &app, None).silent,
            "global banners off"
        );
        let v = decide(
            true,
            &global,
            &AppKeys {
                show_banners: false,
                ..app
            },
            None,
        );
        assert!(v.silent && v.send);
        let v = decide(
            true,
            &global,
            &AppKeys {
                enable_sound_alerts: false,
                ..app
            },
            None,
        );
        assert!(v.silent && v.send);
        let v = decide(
            true,
            &global,
            &AppKeys {
                enable: false,
                ..app
            },
            None,
        );
        assert!(!v.send && !v.silent);
    }

    #[test]
    fn gsettings_output_parses() {
        let out = "org.gnome.desktop.notifications show-banners false\n\
                   org.gnome.desktop.notifications application-children ['a', 'b']\n\
                   org.gnome.desktop.notifications show-in-lock-screen true\n";
        assert_eq!(
            parse_list(out),
            vec![
                ("show-banners".to_string(), false),
                ("show-in-lock-screen".to_string(), true)
            ]
        );
        assert_eq!(
            parse_monitor_line("enable: false"),
            Some(("enable".into(), false))
        );
        assert_eq!(parse_monitor_line("application-id: 'x'"), None);
        assert_eq!(parse_monitor_line("garbage"), None);
        let mut a = AppKeys::default();
        a.set("enable", false);
        a.set("enable-sound-alerts", false);
        a.set("show-banners", false);
        a.set("show-in-lock-screen", false);
        a.set("details-in-lock-screen", true);
        a.set("force-expanded", true);
        assert_eq!(
            a,
            AppKeys {
                enable: false,
                enable_sound_alerts: false,
                show_banners: false,
                show_in_lock_screen: false,
                details_in_lock_screen: true
            }
        );
        let mut gl = Global::default();
        gl.set("show-banners", false);
        gl.set("show-in-lock-screen", false);
        gl.set("other", true);
        assert_eq!(gl, g(false, false));
    }

    /// A `gsettings` that answers from files in `dir`: `<target>.list` for `list-recursively` and
    /// `<target>.monitor` for `monitor`, which prints it and exits.
    #[cfg(unix)]
    fn fake(dir: &std::path::Path) -> String {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("gsettings");
        let script = format!(
            "#!/bin/sh\nd={}\nt=$(echo \"$2\" | tr '/:' '__')\n\
             case \"$1\" in\n\
             list-recursively) echo \"$*\" >> $d/calls; [ -f \"$d/$t.list\" ] && cat \"$d/$t.list\"; exit 0;;\n\
             monitor) [ -f \"$d/$t.monitor\" ] && cat \"$d/$t.monitor\" && sleep 2; exit 0;;\n\
             esac\nexit 1\n",
            dir.display()
        );
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_str().unwrap().to_string()
    }

    #[cfg(unix)]
    fn wait(what: &str, mut ok: impl FnMut() -> bool) {
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while !ok() {
            assert!(
                std::time::Instant::now() < end,
                "gave up waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn app_keys_are_read_once_and_followed() {
        let dir = tempfile::tempdir().unwrap();
        let prog = fake(dir.path());
        std::fs::write(
            dir.path().join("org.gnome.desktop.notifications.list"),
            "org.gnome.desktop.notifications show-in-lock-screen false\n",
        )
        .unwrap();
        let t = "org.gnome.desktop.notifications.application__org_gnome_desktop_notifications_application_org-example-chat_";
        std::fs::write(
            dir.path().join(format!("{t}.list")),
            "x enable true\nx details-in-lock-screen true\nx show-banners true\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(format!("{t}.monitor")),
            "show-banners: false\n",
        )
        .unwrap();
        let s = GuestSettings::start(prog);
        // The global key was read: the lock screen is hidden whatever the app says.
        let v = s.verdict(Some("org.example.Chat"), None);
        assert_eq!(v.lock_screen, LockScreen::Hide);
        // The monitor's line turns the app's banners off, so it goes silent.
        wait("the monitor", || {
            s.verdict(Some("org.example.Chat"), None).silent
        });
        for _ in 0..3 {
            s.verdict(Some("org.example.Chat"), None);
        }
        let calls = std::fs::read_to_string(dir.path().join("calls")).unwrap();
        let apps = calls.lines().filter(|l| l.contains("application:")).count();
        assert_eq!(apps, 1, "read once: {calls}");
        // An unknown app gets the global keys only.
        let v = s.verdict(None, None);
        assert_eq!(v.lock_screen, LockScreen::Hide);
        assert!(!v.silent);
    }

    #[cfg(unix)]
    #[test]
    fn a_monitor_run_says_whether_it_spoke() {
        let dir = tempfile::tempdir().unwrap();
        let prog = fake(dir.path());
        std::fs::write(
            dir.path().join("a_b.monitor"),
            "show-banners: false\nenable: true\n",
        )
        .unwrap();
        let s = GuestSettings::start(prog);
        let seen = Mutex::new(Vec::new());
        let record =
            |_: &mut State, k: &str, v: bool| seen.lock().unwrap().push((k.to_string(), v));
        assert!(s.monitor_once("a/b", &record));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("show-banners".to_string(), false),
                ("enable".to_string(), true)
            ]
        );
        // Nothing to say, and no such program.
        assert!(!s.monitor_once("other", &record));
        let gone = GuestSettings::start("/no/such/gsettings");
        assert!(!gone.monitor_once("a/b", &record));
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn only_so_many_apps_are_followed() {
        let dir = tempfile::tempdir().unwrap();
        let s = GuestSettings::start(fake(dir.path()));
        for i in 0..MAX_APP_MONITORS + 8 {
            s.verdict(Some(&format!("org.example.App{i}")), None);
        }
        let st = s.lock();
        assert_eq!(st.monitors, MAX_APP_MONITORS);
        assert_eq!(st.apps.len(), MAX_APP_MONITORS);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_schema_reads_as_defaults() {
        // `false` fails every call and prints nothing.
        let s = GuestSettings::start("false");
        let v = s.verdict(Some("org.example.App"), None);
        assert_eq!(
            v,
            decide(true, &Global::default(), &AppKeys::default(), None)
        );
        let s = GuestSettings::start("/no/such/gsettings");
        assert!(s.verdict(Some("x"), None).send);
    }

    #[cfg(unix)]
    #[test]
    fn do_not_disturb_remembers_the_users_banners() {
        let dir = tempfile::tempdir().unwrap();
        let prog = fake(dir.path());
        let list = dir.path().join("org.gnome.desktop.notifications.list");
        // The user has banners on: Do Not Disturb writes false, and ending it puts true back.
        std::fs::write(
            &list,
            "org.gnome.desktop.notifications show-in-lock-screen false\norg.gnome.desktop.notifications show-banners true\n",
        )
        .unwrap();
        let s = GuestSettings::start(prog.clone());
        assert_eq!(s.do_not_disturb(true), Some(false));
        // The write shows up in the live key, which no longer counts.
        std::fs::write(
            &list,
            "org.gnome.desktop.notifications show-banners false\n",
        )
        .unwrap();
        assert_eq!(
            s.do_not_disturb(true),
            Some(false),
            "a repeat keeps the first value"
        );
        assert!(!s.verdict(None, None).silent);
        assert_eq!(s.do_not_disturb(false), Some(true));
        std::fs::write(&list, "org.gnome.desktop.notifications show-banners true\n").unwrap();
        assert_eq!(s.do_not_disturb(false), None, "banners were on all along");

        // The user has banners off themselves: that is what comes back.
        std::fs::write(
            &list,
            "org.gnome.desktop.notifications show-banners false\n",
        )
        .unwrap();
        let s = GuestSettings::start(prog.clone());
        assert!(s.verdict(None, None).silent);
        assert_eq!(s.do_not_disturb(true), Some(false));
        assert!(s.verdict(None, None).silent, "still the user's choice");
        assert_eq!(s.do_not_disturb(false), Some(false));

        // Off with banners off and no Do Not Disturb of ours before: left over from an earlier link.
        let s = GuestSettings::start(prog);
        assert_eq!(s.do_not_disturb(false), Some(true));
    }
}
