//! gnome-settings-daemon without gnome-session (#68).
//!
//! A droidc GNOME session runs `gnome-shell` alone, so nothing starts the image's `gsd-*` daemons:
//! GNOME starts them from `org.gnome.SettingsDaemon.<Name>.target` units that require
//! `gnome-session-initialized.target`, which only `gnome-session` reaches. Without them X11 apps get
//! no XSETTINGS (theme, dark mode, fonts, and at scale 2 they draw at half size), media keys do
//! nothing, and night light, keyboard, sound and date & time settings have nothing behind them.
//!
//! The daemons themselves need no session manager: each tries to register with
//! `org.gnome.SessionManager` and carries on when that fails. So the session starts the binaries
//! directly, the same with or without `systemd --user`, once the shell's display is up (they are GTK
//! programs and need one); `gsd-xsettings` waits for the session's X display.
//!
//! Left out: Power (Android owns suspend and the screen), ScreensaverProxy (it forwards to the session
//! manager, which isn't there), Sharing, Wacom, Smartcard, UsbProtection, PrintNotifications, Rfkill
//! and Wwan (the guest has none of their hardware or services).

use rookery::loader::Loader;
use rookery::paths::{Scope, SearchPath, UserDirs};
use std::path::{Path, PathBuf};

/// One gnome-settings-daemon plugin: its D-Bus name suffix and binary name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Daemon {
    /// `org.gnome.SettingsDaemon.<dbus>`
    pub dbus: &'static str,
    /// `gsd-<plugin>`
    pub plugin: &'static str,
    /// Needs the session's X display (`gsd-xsettings`).
    pub x11: bool,
}

pub const DAEMONS: [Daemon; 8] = [
    Daemon {
        dbus: "A11ySettings",
        plugin: "a11y-settings",
        x11: false,
    },
    Daemon {
        dbus: "Color",
        plugin: "color",
        x11: false,
    },
    Daemon {
        dbus: "Datetime",
        plugin: "datetime",
        x11: false,
    },
    Daemon {
        dbus: "Housekeeping",
        plugin: "housekeeping",
        x11: false,
    },
    Daemon {
        dbus: "Keyboard",
        plugin: "keyboard",
        x11: false,
    },
    Daemon {
        dbus: "MediaKeys",
        plugin: "media-keys",
        x11: false,
    },
    Daemon {
        dbus: "Sound",
        plugin: "sound",
        x11: false,
    },
    Daemon {
        dbus: "XSettings",
        plugin: "xsettings",
        x11: true,
    },
];

impl Daemon {
    pub fn bus_name(&self) -> String {
        format!("org.gnome.SettingsDaemon.{}", self.dbus)
    }
}

/// Where to look for the daemons in the image.
pub struct Finder {
    units: SearchPath,
    libexec: Vec<PathBuf>,
}

impl Finder {
    /// The image's user unit path, then the usual libexec directories (Fedora and Debian use
    /// `/usr/libexec`, Arch `/usr/lib`).
    pub fn from_env() -> Finder {
        Finder {
            units: SearchPath::new(
                Scope::User,
                &UserDirs::from_env(),
                std::env::var("SYSTEMD_UNIT_PATH").ok().as_deref(),
            ),
            libexec: ["/usr/libexec", "/usr/lib/gnome-settings-daemon", "/usr/lib"]
                .into_iter()
                .map(PathBuf::from)
                .collect(),
        }
    }

    pub fn new(units: SearchPath, libexec: Vec<PathBuf>) -> Finder {
        Finder { units, libexec }
    }

    /// The daemon's command: its unit's `ExecStart=` when the image ships the unit, else
    /// `gsd-<plugin>` in a libexec directory. None when the image doesn't have it.
    pub fn argv(&self, d: &Daemon) -> Option<Vec<String>> {
        let unit = Loader::new(self.units.clone()).load_str(&format!("{}.service", d.bus_name()));
        if let Some(argv) = unit
            .ok()
            .filter(|u| u.fragment.is_some())
            .and_then(|u| exec_start(&u.words("Service", "ExecStart")))
        {
            return Some(argv);
        }
        let name = format!("gsd-{}", d.plugin);
        self.libexec
            .iter()
            .map(|dir| dir.join(&name))
            .find(|p| p.is_file())
            .map(|p| vec![p.display().to_string()])
    }
}

/// `ExecStart=` words without systemd's prefixes (`@-:+!`); None for a binary that isn't there
/// (a unit left behind by an uninstalled plugin) or a path that isn't absolute.
fn exec_start(words: &[String]) -> Option<Vec<String>> {
    let (first, rest) = words.split_first()?;
    let bin = first.trim_start_matches(['@', '-', ':', '+', '!']);
    if !Path::new(bin).is_absolute() || !Path::new(bin).is_file() {
        return None;
    }
    let mut argv = vec![bin.to_string()];
    // `@` gives argv[0] as the second word; the program sees it, droidc doesn't need it.
    let rest = if first.starts_with('@') && !rest.is_empty() {
        &rest[1..]
    } else {
        rest
    };
    argv.extend(rest.iter().cloned());
    Some(argv)
}

/// Whether something on the session bus already owns `name` (an image whose own session starts gsd).
pub fn owned(name: &str) -> bool {
    zbus::blocking::Connection::session()
        .and_then(|c| {
            c.call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &(name,),
            )
        })
        .and_then(|r| r.body().deserialize::<bool>())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn exe(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "#!/bin/sh\n").unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn finds_daemons_by_unit_then_libexec() {
        let d = tempfile::tempdir().unwrap();
        let units = d.path().join("units");
        let libexec = d.path().join("libexec");
        fs::create_dir_all(&units).unwrap();
        let bin = d.path().join("odd/gsd-color");
        exe(&bin);
        fs::write(
            units.join("org.gnome.SettingsDaemon.Color.service"),
            format!(
                "[Service]\nType=dbus\nExecStart=-{} --verbose\n",
                bin.display()
            ),
        )
        .unwrap();
        // a unit for a binary that is gone falls through to libexec
        fs::write(
            units.join("org.gnome.SettingsDaemon.Sound.service"),
            "[Service]\nExecStart=/nonexistent/gsd-sound\n",
        )
        .unwrap();
        exe(&libexec.join("gsd-sound"));
        let f = Finder::new(SearchPath::from_dirs([&units]), vec![libexec.clone()]);
        let by = |dbus: &str| DAEMONS.iter().find(|d| d.dbus == dbus).unwrap();
        assert_eq!(
            f.argv(by("Color")),
            Some(vec![bin.display().to_string(), "--verbose".into()])
        );
        assert_eq!(
            f.argv(by("Sound")),
            Some(vec![libexec.join("gsd-sound").display().to_string()])
        );
        assert_eq!(f.argv(by("MediaKeys")), None, "not in the image");
    }

    #[test]
    fn exec_start_prefixes() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("gsd-keyboard");
        exe(&bin);
        let b = bin.display().to_string();
        let w = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(exec_start(&w(&[&b])), Some(w(&[&b])));
        assert_eq!(
            exec_start(&w(&[&format!("@{b}"), "gsd", "-v"])),
            Some(w(&[&b, "-v"]))
        );
        assert_eq!(exec_start(&w(&["gsd-keyboard"])), None, "relative");
        assert_eq!(exec_start(&[]), None);
    }

    #[test]
    fn leaves_out_what_cannot_work_here() {
        let names: Vec<&str> = DAEMONS.iter().map(|d| d.dbus).collect();
        for gone in [
            "Power",
            "ScreensaverProxy",
            "Rfkill",
            "Wwan",
            "Smartcard",
            "UsbProtection",
            "PrintNotifications",
        ] {
            assert!(!names.contains(&gone), "{gone}");
        }
        assert_eq!(
            DAEMONS
                .iter()
                .filter(|d| d.x11)
                .map(|d| d.dbus)
                .collect::<Vec<_>>(),
            ["XSettings"]
        );
        assert_eq!(
            DAEMONS[0].bus_name(),
            "org.gnome.SettingsDaemon.A11ySettings"
        );
    }
}
