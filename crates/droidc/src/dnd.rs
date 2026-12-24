//! The guest's own Do Not Disturb switch, carried to Android.
//!
//! GNOME's and Phosh's switches are both the global `show-banners` key of
//! `org.gnome.desktop.notifications`. `droidc host-link` already sets it when Android's Do Not Disturb
//! changes (`do-not-disturb`); this follows the key the other way and writes `priority` or `off` to the
//! host's `/run/android/dnd/mode`. The host makes that file writable only for a connected container, once
//! the person gave the host app Android's "Do Not Disturb access": elsewhere the write fails and the
//! switch hides the guest's banners alone, as before.
//!
//! Only a change counts, and only once the host has said what Android's state is: banners a person
//! turned off long ago must not silence the phone each time a session starts.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The host's file in the guest.
pub const FILE: &str = "/run/android/dnd/mode";
const SCHEMA: &str = "org.gnome.desktop.notifications";
const KEY: &str = "show-banners";
/// Wait before following a monitor that ran and then stopped.
const RESTART_AFTER: Duration = Duration::from_secs(5);

/// Android's Do Not Disturb as last known: `None` until the host says.
#[derive(Debug, Default)]
pub struct Android(Mutex<Option<bool>>);

impl Android {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<bool>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The host said Android's is `on`. To be called before the key is written, so the guest's change
    /// that follows is known not to be the person's.
    pub fn set(&self, on: bool) {
        *self.lock() = Some(on);
    }

    /// The guest's banners are now shown or not: what to write to the host's file, or `None` where
    /// Android already matches or isn't known.
    fn banners(&self, shown: bool) -> Option<&'static str> {
        let on = !shown;
        let mut known = self.lock();
        if (*known)? == on {
            return None;
        }
        *known = Some(on);
        Some(if on { "priority" } else { "off" })
    }
}

/// `show-banners: false`, as `gsettings monitor` prints a change of one key.
fn parse(line: &str) -> Option<bool> {
    let (key, value) = line.trim().split_once(':')?;
    if key != KEY {
        return None;
    }
    value.trim().parse().ok()
}

/// One run of the monitor. True when it said something before it ended.
fn follow_once(program: &str, android: &Android, file: &std::path::Path) -> bool {
    let mut cmd = Command::new(program);
    cmd.args(["monitor", SCHEMA, KEY])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SIGTERM when host-link goes, so no monitor outlives it.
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
            let Some(shown) = parse(&line) else { continue };
            said = true;
            let Some(mode) = android.banners(shown) else {
                continue;
            };
            // The file is the host's: never make one where it has none.
            let wrote = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(file)
                .and_then(|mut f| {
                    std::io::Write::write_all(&mut f, format!("{mode}\n").as_bytes())
                });
            if wrote.is_err() {
                // Not allowed here: Android stays as it was.
                android.set(shown);
            } else {
                eprintln!("host-link: do not disturb: {mode} asked of Android");
            }
        }
    }
    let _ = child.wait();
    said
}

/// Follows the guest's switch on a thread of its own, with the program from `DROIDC_GSETTINGS` or
/// `gsettings`, until it can't be run.
pub fn start(android: Arc<Android>, file: PathBuf) {
    let program = std::env::var("DROIDC_GSETTINGS").unwrap_or_else(|_| "gsettings".into());
    std::thread::spawn(move || {
        while follow_once(&program, &android, &file) {
            std::thread::sleep(RESTART_AFTER);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_a_change_from_a_known_state_reaches_android() {
        let a = Android::default();
        assert_eq!(a.banners(false), None, "the host hasn't said yet");
        a.set(false);
        assert_eq!(a.banners(true), None);
        assert_eq!(a.banners(false), Some("priority"));
        assert_eq!(a.banners(false), None);
        assert_eq!(a.banners(true), Some("off"));
        // The host's own change comes back through the key.
        a.set(true);
        assert_eq!(a.banners(false), None);
    }

    #[test]
    fn monitor_lines() {
        assert_eq!(parse("show-banners: false"), Some(false));
        assert_eq!(parse("  show-banners: true\n"), Some(true));
        assert_eq!(parse("show-in-lock-screen: true"), None);
        assert_eq!(parse("show-banners: maybe"), None);
    }

    /// A stand-in `gsettings` in its own directory; written by `sh`, so no other test's fork can hold
    /// it open for writing when it is run.
    fn fake(dir: &std::path::Path, says: &str) -> String {
        let p = dir.join("gsettings");
        let ok = Command::new("sh")
            .args([
                "-c",
                "printf '#!/bin/sh\\nprintf \"%s\"\\n' \"$1\" > \"$2\"",
                "sh",
                says,
            ])
            .arg(&p)
            .status()
            .unwrap();
        assert!(ok.success());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.to_str().unwrap().into()
    }

    #[test]
    fn the_switch_is_written_to_the_host_s_file() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("mode");
        std::fs::write(&file, "off\n").unwrap();
        let program = fake(d.path(), "show-banners: false\\\\n");
        let a = Android::default();
        a.set(false);
        assert!(follow_once(&program, &a, &file));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "priority\n");
        assert_eq!(*a.lock(), Some(true));
    }

    #[test]
    fn without_the_host_s_file_android_is_known_not_to_have_changed() {
        let d = tempfile::tempdir().unwrap();
        let program = fake(d.path(), "show-banners: false\\\\n");
        let a = Android::default();
        a.set(false);
        let file = d.path().join("missing");
        assert!(follow_once(&program, &a, &file));
        assert_eq!(*a.lock(), Some(false));
        assert!(!file.exists(), "no file is made");
        assert!(!follow_once("/no/such/gsettings", &a, &file));
    }
}
