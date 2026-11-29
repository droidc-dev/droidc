//! GNOME Shell extensions that a software-rendered session turns off (#67).
//!
//! On Android the guest has no GPU driver, so Mutter renders with Mesa's llvmpipe
//! (`LIBGL_ALWAYS_SOFTWARE=1`). `blur-my-shell` then repaints the whole frame as fast as llvmpipe can
//! for as long as a notification banner is shown, and GNOME holds a banner while nobody touches the
//! session: one notification on an unattended tablet keeps three to six cores busy indefinitely.
//!
//! So before a software-rendered session starts, droidc adds the extensions in [`HEAVY`] to
//! `org.gnome.shell disabled-extensions` (which GNOME Shell honours over `enabled-extensions`), once,
//! and notes each one it turned off in `$XDG_STATE_HOME/droidc/software-render-disabled`. An extension
//! listed there is left alone afterwards, so turning it back on in Extensions sticks. A session with a
//! GPU takes back what droidc turned off and forgets it. The image is not changed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Extensions too heavy for llvmpipe, by UUID.
pub const HEAVY: &[&str] = &["blur-my-shell@aunetx"];

const SCHEMA: &str = "org.gnome.shell";
const KEY: &str = "disabled-extensions";
/// One `gsettings` run may wait this long on the bus and dconf before the session goes on without it.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Whether the session's GL renders in software: `LIBGL_ALWAYS_SOFTWARE` set to anything but `0`
/// or `false`, or Mesa's Gallium driver forced to a software rasteriser.
pub fn software_rendering(var: impl Fn(&str) -> Option<String>) -> bool {
    let truthy = |v: Option<String>| {
        v.map(|v| v.trim().to_ascii_lowercase())
            .is_some_and(|v| !v.is_empty() && v != "0" && v != "false")
    };
    truthy(var("LIBGL_ALWAYS_SOFTWARE"))
        || var("GALLIUM_DRIVER")
            .is_some_and(|d| matches!(d.trim(), "llvmpipe" | "softpipe" | "swr"))
}

/// `$XDG_STATE_HOME/droidc/software-render-disabled` (`~/.local/state` when unset, per the XDG
/// Base Directory spec); `None` without a home.
pub fn marker_path(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let state = var("XDG_STATE_HOME")
        .filter(|s| s.starts_with('/'))
        .map(PathBuf::from)
        .or_else(|| {
            var("HOME")
                .filter(|h| !h.is_empty())
                .map(|h| Path::new(&h).join(".local/state"))
        })?;
    Some(state.join("droidc/software-render-disabled"))
}

/// Parses a `gsettings get` string array: `['a', 'b']` or `@as []`.
pub fn parse_strv(s: &str) -> Option<Vec<String>> {
    let s = s.trim();
    let s = s.strip_prefix("@as").unwrap_or(s).trim();
    let inner = s.strip_prefix('[')?.strip_suffix(']')?;
    let mut out = Vec::new();
    let mut chars = inner.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace() || *c == ',') {
            chars.next();
        }
        let Some(q) = chars.next() else {
            return Some(out);
        };
        if q != '\'' && q != '"' {
            return None;
        }
        let mut item = String::new();
        loop {
            match chars.next()? {
                '\\' => item.push(chars.next()?),
                c if c == q => break,
                c => item.push(c),
            }
        }
        out.push(item);
    }
}

/// Formats a string array as GVariant text for `gsettings set`.
pub fn format_strv(v: &[String]) -> String {
    let items: Vec<String> = v
        .iter()
        .map(|s| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect();
    format!("[{}]", items.join(", "))
}

/// What a session start does to `disabled-extensions` and to the marker, from both as they are.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    /// The new `disabled-extensions`, if it changes.
    pub disabled: Option<Vec<String>>,
    /// The new marker contents, if they change (empty: remove the file).
    pub marker: Option<Vec<String>>,
}

pub fn plan(software: bool, disabled: &[String], marked: &[String]) -> Plan {
    let mut new_disabled = disabled.to_vec();
    let mut new_marked = marked.to_vec();
    if software {
        for ext in HEAVY {
            if marked.iter().any(|m| m == ext) {
                continue; // turned off once already: whatever the user did since stands
            }
            new_marked.push(ext.to_string());
            if !disabled.iter().any(|d| d == ext) {
                new_disabled.push(ext.to_string());
            }
        }
    } else {
        new_disabled.retain(|d| !marked.contains(d));
        new_marked.clear();
    }
    Plan {
        disabled: (new_disabled != disabled).then_some(new_disabled),
        marker: (new_marked != marked).then_some(new_marked),
    }
}

/// Runs the image's `gsettings` (or `DROIDC_GSETTINGS`) with `args`; its stdout on success.
fn gsettings(args: &[&str]) -> Result<String, String> {
    let program = std::env::var("DROIDC_GSETTINGS").unwrap_or_else(|_| "gsettings".into());
    let mut child = Command::new(&program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{program} {}: timed out", args.join(" ")));
            }
            Err(e) => return Err(format!("{program}: {e}")),
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

fn read_marker(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn write_marker(path: &Path, marked: &[String]) -> std::io::Result<()> {
    if marked.is_empty() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, marked.join("\n") + "\n")
}

/// Whether `exec` starts GNOME Shell, the only session these extensions belong to. A leading
/// `env NAME=value ...`, as desktop entries often write it, is skipped.
pub fn is_gnome_shell(exec: &[String]) -> bool {
    let name = |p: &String| Path::new(p).file_name().map(|n| n.to_owned());
    let mut args = exec.iter();
    let mut first = args.next();
    if first.and_then(name).is_some_and(|n| n == "env") {
        first = args.find(|a| !a.contains('='));
    }
    first.and_then(name).is_some_and(|n| n == "gnome-shell")
}

/// Applies the policy for a session about to start. Every failure is a warning: the session starts
/// either way. Returns the extensions it turned off, for the log.
pub fn apply(var: impl Fn(&str) -> Option<String> + Copy) -> Vec<String> {
    let software = software_rendering(var);
    let Some(marker) = marker_path(var) else {
        return Vec::new();
    };
    let marked = read_marker(&marker);
    if !software && marked.is_empty() {
        return Vec::new(); // nothing to undo: don't run gsettings at all
    }
    let current = match gsettings(&["get", SCHEMA, KEY]).map(|o| parse_strv(&o)) {
        Ok(Some(v)) => v,
        Ok(None) => {
            eprintln!("warn: {SCHEMA} {KEY}: unreadable value");
            return Vec::new();
        }
        Err(e) => {
            eprintln!("warn: {SCHEMA} {KEY}: {e}");
            return Vec::new();
        }
    };
    let p = plan(software, &current, &marked);
    if let Some(want) = &p.disabled {
        let value = format_strv(want);
        if let Err(e) = gsettings(&["set", SCHEMA, KEY, &value]) {
            eprintln!("warn: {SCHEMA} {KEY}: {e}");
            return Vec::new();
        }
        // gsettings exits 0 when dconf could not save (no bus): only a value read back counts.
        match gsettings(&["get", SCHEMA, KEY]).map(|o| parse_strv(&o)) {
            Ok(Some(v)) if &v == want => {}
            _ => {
                eprintln!("warn: {SCHEMA} {KEY}: the change did not stick");
                return Vec::new();
            }
        }
    }
    if let Some(m) = &p.marker {
        if let Err(e) = write_marker(&marker, m) {
            eprintln!("warn: {}: {e}", marker.display());
        }
    }
    let turned_off: Vec<String> = match &p.disabled {
        Some(want) if software => want
            .iter()
            .filter(|w| !current.contains(w))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    if !turned_off.is_empty() {
        eprintln!(
            "note: software rendering: turned off {} (turn it back on in Extensions to keep it)",
            turned_off.join(", ")
        );
    }
    turned_off
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env<'a>(m: &'a HashMap<&str, &str>) -> impl Fn(&str) -> Option<String> + Copy + 'a {
        move |k| m.get(k).map(|v| v.to_string())
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn software_rendering_is_read_from_mesas_variables() {
        let on = |pairs: &[(&'static str, &'static str)]| {
            let m: HashMap<&str, &str> = pairs.iter().cloned().collect();
            software_rendering(env(&m))
        };
        assert!(on(&[("LIBGL_ALWAYS_SOFTWARE", "1")]));
        assert!(on(&[("LIBGL_ALWAYS_SOFTWARE", "true")]));
        assert!(!on(&[("LIBGL_ALWAYS_SOFTWARE", "0")]));
        assert!(!on(&[("LIBGL_ALWAYS_SOFTWARE", "false")]));
        assert!(!on(&[("LIBGL_ALWAYS_SOFTWARE", "")]));
        assert!(on(&[("GALLIUM_DRIVER", "llvmpipe")]));
        assert!(!on(&[("GALLIUM_DRIVER", "freedreno")]));
        assert!(!on(&[]));
    }

    #[test]
    fn the_marker_follows_xdg_state_home() {
        let m = HashMap::from([("HOME", "/home/u")]);
        assert_eq!(
            marker_path(env(&m)).unwrap(),
            Path::new("/home/u/.local/state/droidc/software-render-disabled")
        );
        let m = HashMap::from([("HOME", "/home/u"), ("XDG_STATE_HOME", "/s")]);
        assert_eq!(
            marker_path(env(&m)).unwrap(),
            Path::new("/s/droidc/software-render-disabled")
        );
        // a relative XDG_STATE_HOME is invalid and ignored, as the spec says
        let m = HashMap::from([("HOME", "/home/u"), ("XDG_STATE_HOME", "rel")]);
        assert!(marker_path(env(&m)).unwrap().starts_with("/home/u"));
        assert!(marker_path(env(&HashMap::new())).is_none());
    }

    #[test]
    fn only_gnome_shell_sessions_have_shell_extensions() {
        assert!(is_gnome_shell(&s(&["/usr/bin/gnome-shell", "--headless"])));
        assert!(is_gnome_shell(&s(&["gnome-shell"])));
        assert!(!is_gnome_shell(&s(&["phosh-session"])));
        assert!(!is_gnome_shell(&[]));
        assert!(is_gnome_shell(&s(&[
            "env",
            "MUTTER_DEBUG=screen-cast",
            "gnome-shell",
            "--headless"
        ])));
        assert!(is_gnome_shell(&s(&[
            "/usr/bin/env",
            "A=1",
            "B=2",
            "/usr/bin/gnome-shell"
        ])));
        assert!(!is_gnome_shell(&s(&["env", "A=1", "phosh-session"])));
        assert!(!is_gnome_shell(&s(&["env", "A=1"])));
    }

    #[test]
    fn string_arrays_round_trip() {
        assert_eq!(parse_strv("@as []\n").unwrap(), Vec::<String>::new());
        assert_eq!(parse_strv("[]").unwrap(), Vec::<String>::new());
        assert_eq!(parse_strv("['a@b', 'c@d']\n").unwrap(), s(&["a@b", "c@d"]));
        assert_eq!(parse_strv(r#"["x", 'it\'s']"#).unwrap(), s(&["x", "it's"]));
        assert!(parse_strv("nonsense").is_none());
        assert!(parse_strv("['open").is_none());
        let v = s(&["a@b", "it's", "back\\slash"]);
        assert_eq!(parse_strv(&format_strv(&v)).unwrap(), v);
        assert_eq!(format_strv(&[]), "[]");
    }

    #[test]
    fn software_sessions_turn_heavy_extensions_off_once() {
        let blur = HEAVY[0];
        // first software session: off, and remembered
        let p = plan(true, &s(&["other@x"]), &[]);
        assert_eq!(p.disabled, Some(s(&["other@x", blur])));
        assert_eq!(p.marker, Some(s(&[blur])));
        // already off by the user: remembered, the setting is left as it is
        let p = plan(true, &s(&[blur]), &[]);
        assert_eq!(p.disabled, None);
        assert_eq!(p.marker, Some(s(&[blur])));
        // turned back on by the user since: left alone
        assert_eq!(
            plan(true, &[], &s(&[blur])),
            Plan {
                disabled: None,
                marker: None
            }
        );
    }

    #[test]
    fn a_gpu_session_takes_back_only_what_droidc_turned_off() {
        let blur = HEAVY[0];
        let p = plan(false, &s(&["other@x", blur]), &s(&[blur]));
        assert_eq!(p.disabled, Some(s(&["other@x"])));
        assert_eq!(p.marker, Some(vec![]));
        // nothing remembered: nothing changes, the user's own choices included
        assert_eq!(
            plan(false, &s(&[blur]), &[]),
            Plan {
                disabled: None,
                marker: None
            }
        );
    }

    #[test]
    fn apply_writes_through_gsettings_and_checks_it_stuck() {
        use std::os::unix::fs::PermissionsExt;
        // `gsettings` runs as a child, and the supervisor tests reap any child of the process.
        let _lock = crate::supervise::CHILD_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let d = tempfile::tempdir().unwrap();
        let store = d.path().join("value");
        std::fs::write(&store, "['other@x']\n").unwrap();
        let fake = d.path().join("gsettings");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\ncase \"$1\" in get) cat {s};; set) [ -e {d}/broken ] || echo \"$4\" > {s};; esac\n",
                s = store.display(),
                d = d.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("DROIDC_GSETTINGS", &fake);
        let home = d.path().join("home");
        let home_s = home.display().to_string();
        let marker = home.join(".local/state/droidc/software-render-disabled");

        // dconf that can't save (gsettings still exits 0): nothing is remembered
        std::fs::write(d.path().join("broken"), "").unwrap();
        let m = HashMap::from([("HOME", home_s.as_str()), ("LIBGL_ALWAYS_SOFTWARE", "1")]);
        assert!(apply(env(&m)).is_empty());
        assert!(!marker.exists());
        std::fs::remove_file(d.path().join("broken")).unwrap();

        assert_eq!(apply(env(&m)), s(&[HEAVY[0]]));
        assert_eq!(
            parse_strv(&std::fs::read_to_string(&store).unwrap()).unwrap(),
            s(&["other@x", HEAVY[0]])
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), HEAVY[0]);
        // the user turns it back on; the next software session leaves it on
        std::fs::write(&store, "['other@x']\n").unwrap();
        assert!(apply(env(&m)).is_empty());
        assert_eq!(
            std::fs::read_to_string(&store).unwrap().trim(),
            "['other@x']"
        );

        // a GPU session after droidc turned it off takes it back
        std::fs::write(&store, format!("['other@x', '{}']\n", HEAVY[0])).unwrap();
        let gpu = HashMap::from([("HOME", home_s.as_str())]);
        assert!(apply(env(&gpu)).is_empty());
        assert_eq!(
            std::fs::read_to_string(&store).unwrap().trim(),
            "['other@x']"
        );
        assert!(!marker.exists());
        std::env::remove_var("DROIDC_GSETTINGS");
    }
}
