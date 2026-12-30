//! The running desktop's display, for the container's terminals (#169).
//!
//! `droidc supervise --session` records the session's display variables in
//! `$XDG_RUNTIME_DIR/droidc/session.env` ([`FILE`]) once the session compositor's own Wayland socket
//! appears there, and again once its X server (Xwayland) takes clients; the file goes when the session
//! ends. A plain `droidc supervise -- cmd` with no display of its own (a Selkie terminal) exports them,
//! except any already set, so GUI programs started from the terminal open in the desktop.
//!
//! A record counts only while its Wayland socket answers: one a crashed session left behind is never
//! used, and nothing is set when no desktop runs. `DISPLAY` likewise only while its X socket answers,
//! and `XAUTHORITY` only while the file is there. Nothing is judged by pid (the guest shares Android's
//! PID namespace; see [`crate::displays`]).

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// The record, under `$XDG_RUNTIME_DIR`.
pub const FILE: &str = "droidc/session.env";
/// What a record may hold, in the order it is written.
pub const VARS: [&str; 6] = [
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "XAUTHORITY",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_DESKTOP",
    "XDG_SESSION_TYPE",
];
const OWNER: &str = "# droidc supervise ";

/// The record's path for `runtime` (`$XDG_RUNTIME_DIR`).
pub fn path(runtime: &Path) -> PathBuf {
    runtime.join(FILE)
}

/// The record's text: who wrote it, then `KEY=VALUE` lines for the known, non-empty, single-line values.
pub fn render(owner: u32, vars: &[(&str, String)]) -> String {
    let mut s = format!("{OWNER}{owner}\n");
    for k in VARS {
        if let Some((_, v)) = vars.iter().find(|(n, v)| *n == k && valid(v)) {
            s.push_str(&format!("{k}={v}\n"));
        }
    }
    s
}

fn valid(v: &str) -> bool {
    !v.is_empty() && !v.chars().any(char::is_control)
}

/// The writer's pid and the known variables in `text`. Anything else is ignored.
pub fn parse(text: &str) -> (Option<u32>, Vec<(String, String)>) {
    let mut owner = None;
    let mut vars = Vec::new();
    for line in text.lines() {
        if let Some(p) = line.strip_prefix(OWNER) {
            owner = p.trim().parse().ok();
        } else if let Some((k, v)) = line.split_once('=') {
            if VARS.contains(&k) && valid(v) && !vars.iter().any(|(n, _)| n == k) {
                vars.push((k.to_string(), v.to_string()));
            }
        }
    }
    (owner, vars)
}

/// Writes the record for the session supervised by `owner`, replacing any other at once (a reader
/// never sees half of one). Only the user may read it.
pub fn write(runtime: &Path, owner: u32, vars: &[(&str, String)]) -> std::io::Result<()> {
    let p = path(runtime);
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = p.with_extension(format!("env.{owner}"));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(render(owner, vars).as_bytes())?;
    drop(f);
    fs::rename(&tmp, &p)
}

/// Removes the record if `owner` wrote it (a later session's is left alone). Returns whether it did.
pub fn remove_if_ours(runtime: &Path, owner: u32) -> bool {
    let p = path(runtime);
    let ours = fs::read_to_string(&p).is_ok_and(|t| parse(&t).0 == Some(owner));
    ours && fs::remove_file(&p).is_ok()
}

/// The X socket of `display` (`:N` or `:N.S`) under `x_tmp` (`/tmp`).
pub(crate) fn x_socket(display: &str, x_tmp: &Path) -> Option<PathBuf> {
    let n = display.strip_prefix(':')?;
    let n = n.split('.').next()?;
    n.parse::<u32>()
        .ok()
        .map(|n| x_tmp.join(format!(".X11-unix/X{n}")))
}

/// The running session's variables from the record in `runtime`, or none when no session answers on
/// the recorded Wayland socket. `DISPLAY` only while its X socket under `x_tmp` answers, `XAUTHORITY`
/// only while that file is there.
pub fn live(runtime: &Path, x_tmp: &Path) -> Vec<(String, String)> {
    let Some((_, vars)) = live_record(runtime) else {
        return Vec::new();
    };
    let x_alive = vars.iter().any(|(k, v)| {
        k == "DISPLAY" && x_socket(v, x_tmp).is_some_and(|s| crate::displays::socket_live(&s))
    });
    vars.into_iter()
        .filter(|(k, v)| match k.as_str() {
            "DISPLAY" => x_alive,
            "XAUTHORITY" => x_alive && Path::new(v).is_file(),
            _ => true,
        })
        .collect()
}

type LiveRecord = (Option<u32>, Vec<(String, String)>);

fn live_record(runtime: &Path) -> Option<LiveRecord> {
    let text = fs::read_to_string(path(runtime)).ok()?;
    let (owner, vars) = parse(&text);
    let (_, wayland) = vars.iter().find(|(k, _)| k == "WAYLAND_DISPLAY")?;
    // A name only: the socket in this runtime dir, as libwayland resolves it.
    (!wayland.contains('/') && crate::displays::socket_live(&runtime.join(wayland)))
        .then_some((owner, vars))
}

/// Identifies the live desktop across updates to its recorded environment. A display name may
/// be reused by the next supervisor, so include the record's writer without probing its pid.
pub(crate) fn live_session(runtime: &Path) -> Option<(u32, String)> {
    let (owner, vars) = live_record(runtime)?;
    let (_, wayland) = vars.into_iter().find(|(k, _)| k == "WAYLAND_DISPLAY")?;
    Some((owner?, wayland))
}

/// What a plain command (no `--session`) should get from the running session: nothing when it has a
/// display of its own (`WAYLAND_DISPLAY` set, as for an app on Selkie's compositor), else the live
/// session's variables that `current` doesn't already set.
pub fn for_command(
    current: impl Fn(&str) -> Option<OsString>,
    runtime: &Path,
    x_tmp: &Path,
) -> Vec<(String, String)> {
    let set = |k: &str| current(k).is_some_and(|v| !v.is_empty());
    if set("WAYLAND_DISPLAY") {
        return Vec::new();
    }
    live(runtime, x_tmp)
        .into_iter()
        .filter(|(k, _)| !set(k))
        .collect()
}

/// The session's X display: the first in `x_tmp/.X11-unix` that is listened on and isn't in `before` (the
/// displays live when the session started), as `:N`. Mutter makes two, and the second is its own, for the
/// X clients it starts before the first opens to everyone. A client on that one waits for ever (#342).
pub fn new_x_display(x_tmp: &Path, before: &[u32]) -> Option<String> {
    live_x_displays(x_tmp)
        .into_iter()
        .filter(|d| !before.contains(d))
        .min()
        .map(|d| format!(":{d}"))
}

/// The X displays in `x_tmp/.X11-unix` that are listened on now.
pub fn live_x_displays(x_tmp: &Path) -> Vec<u32> {
    let dir = x_tmp.join(".X11-unix");
    fs::read_dir(&dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with('X'))
                .filter_map(|n| crate::displays::x_display(&n))
                .filter(|d| crate::displays::socket_live(&dir.join(format!("X{d}"))))
                .collect()
        })
        .unwrap_or_default()
}

/// Mutter's Xwayland auth files in `runtime` (`.mutter-Xwaylandauth.*`).
pub fn mutter_auth_files(runtime: &Path) -> Vec<PathBuf> {
    fs::read_dir(runtime)
        .map(|rd| {
            rd.flatten()
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(|n| n.starts_with(".mutter-Xwaylandauth."))
                })
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default()
}

/// The newest of Mutter's auth files in `runtime` that isn't in `before`: the session's `XAUTHORITY`.
/// None for a compositor that keeps no auth file (wlroots' Xwayland, Phosh's).
pub fn new_auth_file(runtime: &Path, before: &[PathBuf]) -> Option<PathBuf> {
    mutter_auth_files(runtime)
        .into_iter()
        .filter(|p| !before.contains(p))
        .max_by_key(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    fn vars(list: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
        list.iter().map(|(k, v)| (*k, v.to_string())).collect()
    }

    #[test]
    fn records_round_trip_and_drop_what_they_dont_know() {
        let text = render(
            42,
            &vars(&[
                ("XDG_CURRENT_DESKTOP", "GNOME"),
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("XAUTHORITY", ""),
                ("DISPLAY", ":0\nEVIL=1"),
            ]),
        );
        assert_eq!(
            text,
            "# droidc supervise 42\nWAYLAND_DISPLAY=wayland-1\nXDG_CURRENT_DESKTOP=GNOME\n"
        );
        let (owner, got) = parse(&format!(
            "{text}LD_PRELOAD=/x.so\nWAYLAND_DISPLAY=wayland-9\n"
        ));
        assert_eq!(owner, Some(42));
        assert_eq!(
            got,
            vec![
                ("WAYLAND_DISPLAY".to_string(), "wayland-1".to_string()),
                ("XDG_CURRENT_DESKTOP".to_string(), "GNOME".to_string()),
            ]
        );
    }

    #[test]
    fn only_a_session_that_answers_counts() {
        let run = tempfile::tempdir().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join(".X11-unix")).unwrap();
        let auth = run.path().join(".mutter-Xwaylandauth.ABC123");
        fs::write(&auth, "").unwrap();
        let record = vars(&[
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("DISPLAY", ":0"),
            ("XAUTHORITY", auth.to_str().unwrap()),
            ("XDG_CURRENT_DESKTOP", "GNOME"),
            ("XDG_SESSION_TYPE", "wayland"),
        ]);
        write(run.path(), 7, &record).unwrap();
        // Nothing listens on wayland-1: a dead session's record.
        assert!(live(run.path(), tmp.path()).is_empty());

        let _wl = UnixListener::bind(run.path().join("wayland-1")).unwrap();
        let got = live(run.path(), tmp.path());
        let keys: Vec<&str> = got.iter().map(|(k, _)| k.as_str()).collect();
        // No X server answers yet: no DISPLAY, and its auth file means nothing.
        assert_eq!(
            keys,
            ["WAYLAND_DISPLAY", "XDG_CURRENT_DESKTOP", "XDG_SESSION_TYPE"]
        );

        let _x = UnixListener::bind(tmp.path().join(".X11-unix/X0")).unwrap();
        let got = live(run.path(), tmp.path());
        assert!(got.contains(&("DISPLAY".into(), ":0".into())), "{got:?}");
        assert!(got.iter().any(|(k, _)| k == "XAUTHORITY"), "{got:?}");

        // A terminal keeps what it already has; a command with its own display gets nothing.
        let env = |k: &str| (k == "XDG_CURRENT_DESKTOP").then(|| OsString::from("KDE"));
        let got = for_command(env, run.path(), tmp.path());
        assert!(
            !got.iter().any(|(k, _)| k == "XDG_CURRENT_DESKTOP"),
            "{got:?}"
        );
        assert!(got.iter().any(|(k, _)| k == "WAYLAND_DISPLAY"), "{got:?}");
        let own = |k: &str| (k == "WAYLAND_DISPLAY").then(|| OsString::from("wayland-0"));
        assert!(for_command(own, run.path(), tmp.path()).is_empty());
    }

    #[test]
    fn a_session_removes_only_its_own_record() {
        let run = tempfile::tempdir().unwrap();
        write(run.path(), 7, &vars(&[("WAYLAND_DISPLAY", "wayland-1")])).unwrap();
        assert!(!remove_if_ours(run.path(), 8));
        assert!(path(run.path()).exists());
        assert!(remove_if_ours(run.path(), 7));
        assert!(!path(run.path()).exists());
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            write(run.path(), 9, &[]).unwrap();
            fs::metadata(path(run.path())).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn the_sessions_x_display_is_the_new_one_that_answers() {
        let tmp = tempfile::tempdir().unwrap();
        let x = tmp.path().join(".X11-unix");
        fs::create_dir(&x).unwrap();
        let _old = UnixListener::bind(x.join("X0")).unwrap();
        let before = live_x_displays(tmp.path());
        assert_eq!(before, vec![0]);
        assert_eq!(new_x_display(tmp.path(), &before), None);
        // A dead socket file doesn't count.
        drop(UnixListener::bind(x.join("X2")).unwrap());
        assert_eq!(new_x_display(tmp.path(), &before), None);
        let _new = UnixListener::bind(x.join("X1")).unwrap();
        assert_eq!(new_x_display(tmp.path(), &before).as_deref(), Some(":1"));
        // Mutter's second one is for itself.
        let _own = UnixListener::bind(x.join("X3")).unwrap();
        assert_eq!(new_x_display(tmp.path(), &before).as_deref(), Some(":1"));
        assert_eq!(x_socket(":1.0", tmp.path()), Some(x.join("X1")));
    }

    #[test]
    fn the_sessions_auth_file_is_the_new_one() {
        let run = tempfile::tempdir().unwrap();
        fs::write(run.path().join(".mutter-Xwaylandauth.OLD"), "").unwrap();
        let before = mutter_auth_files(run.path());
        assert_eq!(new_auth_file(run.path(), &before), None);
        fs::write(run.path().join(".mutter-Xwaylandauth.NEW"), "").unwrap();
        assert_eq!(
            new_auth_file(run.path(), &before),
            Some(run.path().join(".mutter-Xwaylandauth.NEW"))
        );
    }
}
